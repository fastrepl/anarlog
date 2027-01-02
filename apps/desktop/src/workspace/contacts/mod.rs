pub mod assets;
pub(crate) mod avatar;
mod data;
pub(crate) mod identity;
mod list;
pub(crate) mod ops;
mod organization;
mod person;

use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, QueryWatch, RuntimeHandle, ServiceError, SessionId};
use futures::{
    FutureExt,
    future::{Either, pending, select},
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Hsla, KeyDownEvent, MouseButton,
    Render, ScrollHandle, SharedString, Window, anchored, deferred, div, prelude::*, px, rgb, svg,
};
use serde_json::Value;

pub use avatar::facehash;
pub use data::Selection;
use data::{ContactsData, RelatedNote};
use list::ContactsList;
use ops::{Kind, Write};
use organization::OrganizationPage;
use person::PersonPage;

use crate::ui::a11y::Accessible;
use crate::{
    ui::{
        components::floating,
        theme::{Theme, radius, theme},
    },
    workspace::resource_list::{MenuCommand, MenuFocus, menu_page},
};

pub enum ContactsEvent {
    Back,
    OpenNote(SessionId),
    OpenSettings(&'static str),
}

enum Page {
    Empty,
    Person(Box<PersonPage>),
    Organization(OrganizationPage),
}

impl Page {
    fn selection(&self) -> Option<Selection> {
        match self {
            Self::Empty => None,
            Self::Person(page) => Some(Selection::Person(page.id.clone())),
            Self::Organization(page) => Some(Selection::Organization(page.id.clone())),
        }
    }
}

pub struct Contacts {
    runtime: RuntimeHandle,
    viewer: Option<Arc<str>>,
    data: Arc<ContactsData>,
    selected: Option<Selection>,
    list: Entity<ContactsList>,
    page: Page,
    menu: bool,
    menu_dismissal: Dismissal,
    menu_focus: MenuFocus,
    prompt: bool,
    crm: crate::product::crm::Enrichment,
    scroll: ScrollHandle,
    focus: FocusHandle,
    contacts_failed: bool,
    notes_failed: bool,
    saving_entries: usize,
    watching: bool,
    watch_cancel: CancellationToken,
    notes_cancel: CancellationToken,
}

impl EventEmitter<ContactsEvent> for Contacts {}

pub(super) const BLUE_600: u32 = 0x155dfc;
pub(super) const BLUE_700: u32 = 0x1447e6;
const RED_50: u32 = 0xfef2f2;
const RED_600: u32 = 0xe7000b;
const RED_800: u32 = 0x9f0712;
const RED_900: u32 = 0x82181a;

pub(super) fn text_xs<E: Styled>(view: E) -> E {
    view.text_size(px(12.)).line_height(px(16.))
}

pub(super) fn text_sm<E: Styled>(view: E) -> E {
    view.text_size(px(14.)).line_height(px(20.))
}

pub(super) fn icon_button(
    id: impl Into<SharedString>,
    icon: &'static str,
    icon_size: f32,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    menu_trigger(id, icon, icon_size, false, colors)
}

pub(super) fn menu_trigger(
    id: impl Into<SharedString>,
    icon: &'static str,
    icon_size: f32,
    open: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    let icon = svg()
        .path(icon)
        .size(px(icon_size))
        .text_color(colors.muted_foreground);
    div()
        .id(id.clone())
        .group(id.clone())
        .size(px(28.))
        .rounded(radius::FULL)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .map(|button| {
            if open {
                button.child(icon)
            } else {
                button
                    .hover(move |style| style.bg(colors.accent))
                    .child(icon.group_hover(id, move |style| style.text_color(colors.foreground)))
            }
        })
}

#[derive(Default)]
pub(super) struct Dismissal(Option<gpui::Point<gpui::Pixels>>);

impl Dismissal {
    pub fn record(&mut self, event: &gpui::MouseDownEvent) {
        self.0 = Some(event.position);
    }

    pub fn closed_by(&mut self, event: &gpui::ClickEvent) -> bool {
        let pressed = match event {
            gpui::ClickEvent::Mouse(click) => Some(click.down.position),
            _ => None,
        };
        let dismissed = self.0.take();
        pressed.is_some() && pressed == dismissed
    }
}

pub(super) fn dropdown(end: bool, top: f32, menu: impl IntoElement) -> gpui::Div {
    let anchor = div().absolute().top(px(top));
    let anchor = if end {
        anchor.right_0()
    } else {
        anchor.left_0()
    };
    anchor.child(deferred(
        anchored()
            .anchor(if end {
                gpui::Anchor::TopRight
            } else {
                gpui::Anchor::TopLeft
            })
            .snap_to_window()
            .child(menu),
    ))
}

pub(super) fn radio_item(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    checked: bool,
    small: bool,
    colors: Theme,
) -> gpui::Stateful<gpui::Div> {
    let item = div()
        .id(id)
        .a11y_menu_radio(label, checked)
        .relative()
        .py(px(6.))
        .pl(px(32.))
        .pr_3()
        .rounded(floating::inner_radius(floating::MENU_PADDING))
        .flex()
        .items_center()
        .text_color(colors.popover_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(colors.accent))
        .when(checked, |item| {
            item.child(
                div()
                    .absolute()
                    .left(px(8.))
                    .size(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(8.))
                            .rounded(radius::FULL)
                            .bg(colors.popover_foreground),
                    ),
            )
        })
        .child(label);
    if small { text_xs(item) } else { text_sm(item) }
}

impl Contacts {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let contacts = cx.entity().downgrade();
        let list = cx.new(|cx| ContactsList::new(contacts, cx));
        Self {
            runtime,
            viewer: None,
            data: Arc::default(),
            selected: None,
            list,
            page: Page::Empty,
            menu: false,
            menu_dismissal: Dismissal::default(),
            menu_focus: MenuFocus::new(cx),
            prompt: false,
            crm: Default::default(),
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            contacts_failed: false,
            notes_failed: false,
            saving_entries: 0,
            watching: false,
            watch_cancel: CancellationToken::new(),
            notes_cancel: CancellationToken::new(),
        }
    }

    pub fn list(&self) -> Entity<ContactsList> {
        self.list.clone()
    }

    pub fn set_viewer(&mut self, viewer: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.viewer != viewer {
            self.viewer = viewer;
            self.list.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        if self.watching {
            return;
        }
        self.watching = true;
        self.load_crm(cx);
        self.watch_cancel.cancel();
        self.watch_cancel = CancellationToken::new();
        let cancel = self.watch_cancel.clone();
        self.watch(
            data::CONTACTS_CHANGES_SQL,
            data::CONTACTS_SQL,
            vec![],
            cancel,
            cx,
            |this| &mut this.contacts_failed,
            |this, rows, cx| {
                let data = Arc::new(data::decode(&rows));
                if data != this.data {
                    this.data = data;
                    this.list.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            },
        );
        if let Page::Person(page) = &self.page {
            let id = page.id.clone();
            self.watch_notes(id, cx);
        }
    }

    pub fn suspend(&mut self) {
        self.watching = false;
        self.watch_cancel.cancel();
        self.notes_cancel.cancel();
    }

    pub fn select(&mut self, selection: Option<Selection>, cx: &mut Context<Self>) {
        self.selected = selection;
        gpui::App::notify(cx, self.list.entity_id());
        cx.notify();
    }

    fn owner(&self) -> SharedString {
        self.data.owner(self.viewer.as_deref())
    }

    fn effective_selection(&self) -> Option<Selection> {
        self.data
            .effective_selection(self.selected.as_ref(), &self.owner())
    }

    fn write(&mut self, write: Write, cx: &mut Context<Self>) {
        let analytics = match &write {
            Write::CreateHuman { .. } => Some(("contact_created", "contacts")),
            Write::Merge { .. } => Some(("contact_merged", "contact_details")),
            _ => None,
        };
        let entry = match &write {
            Write::Entry {
                id,
                channel,
                row,
                rows,
                ..
            } => Some((id.clone(), *channel, Some(*row), rows.clone())),
            Write::EntryLabel {
                id, channel, rows, ..
            } => Some((id.clone(), *channel, None, rows.clone())),
            Write::FinishEmail { id, rows, .. } => {
                Some((id.clone(), data::Channel::Email, None, rows.clone()))
            }
            _ => None,
        };
        self.saving_entries += usize::from(entry.is_some());
        let reply = ops::submit(&self.runtime, write);
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if let Some((id, channel, row, rows)) = entry {
                let _ = this.update(cx, |this, cx| {
                    this.saving_entries -= 1;
                    let refused = matches!(result, Err(ServiceError::Conflict));
                    this.entry_answered(&id, channel, row, &rows, refused);
                    cx.notify();
                });
            }
            match result {
                Ok(()) => match analytics {
                    Some(("contact_created", entry_point)) => crate::telemetry::track(
                        "contact_created",
                        &[
                            ("entry_point", serde_json::json!(entry_point)),
                            ("has_email", serde_json::json!(false)),
                        ],
                    ),
                    Some(("contact_merged", entry_point)) => crate::telemetry::track(
                        "contact_merged",
                        &[("entry_point", serde_json::json!(entry_point))],
                    ),
                    _ => {}
                },
                Err(error) => {
                    tracing::error!(%error, "contacts write failed");
                    cx.update(|cx| {
                        let (error, _) = crate::i18n::service_error(&error, cx);
                        crate::application::toasts::localized_error(
                            crate::i18n::tf_resolved(
                                "Could not save the contact: {error}",
                                &[("error", &error)],
                                cx,
                            ),
                            cx,
                        )
                    });
                }
            }
        })
        .detach();
    }

    fn toggle_pin(&mut self, kind: Kind, id: SharedString, cx: &mut Context<Self>) {
        self.write(Write::TogglePin(kind, id.to_string()), cx);
    }

    fn set_self_human(&mut self, id: Option<SharedString>, cx: &mut Context<Self>) {
        let write = match id {
            Some(id) => Write::MarkSelfHuman {
                id: id.to_string(),
                owner: self.owner().to_string(),
            },
            None => Write::SetSelfHuman(None),
        };
        self.write(write, cx);
    }

    fn delete(&mut self, kind: Kind, id: SharedString, cx: &mut Context<Self>) {
        self.write(Write::Delete(kind, id.to_string()), cx);
        self.select(None, cx);
    }

    fn create_person(&mut self, name: String, cx: &mut Context<Self>) {
        let id = uuid::Uuid::new_v4().to_string();
        self.write(
            Write::CreateHuman {
                id: id.clone(),
                owner: data::LOCAL_OWNER.into(),
                name,
            },
            cx,
        );
        self.select(Some(Selection::Person(id.into())), cx);
    }

    fn set_avatar(
        &mut self,
        kind: Kind,
        id: SharedString,
        avatar: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.write(Write::Avatar(kind, id.to_string(), avatar), cx);
    }

    fn upload_avatar(&mut self, kind: Kind, id: SharedString, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let encoded = cx
                .background_spawn(async move { avatar_data_url(&std::fs::read(path)?) })
                .await;
            let _ = this.update(cx, |this, cx| match encoded {
                Ok(url) => this.set_avatar(kind, id, Some(url), cx),
                Err(error) => {
                    tracing::error!(%error, "could not process the avatar image");
                }
            });
        })
        .detach();
    }

    fn cancel_notes_watch(&mut self, cx: &mut Context<Self>) {
        self.notes_cancel.cancel();
        if std::mem::take(&mut self.notes_failed) {
            cx.notify();
        }
    }

    fn watch_notes(&mut self, id: SharedString, cx: &mut Context<Self>) {
        self.cancel_notes_watch(cx);
        self.notes_cancel = CancellationToken::new();
        let cancel = self.notes_cancel.clone();
        self.watch(
            data::NOTES_CHANGES_SQL,
            data::NOTES_SQL,
            vec![Value::from(id.to_string())],
            cancel,
            cx,
            |this| &mut this.notes_failed,
            move |this, rows, cx| {
                let notes = data::decode_notes(&rows);
                if let Page::Person(page) = &mut this.page
                    && page.id == id
                    && (page.notes.as_deref() != Some(notes.as_slice()))
                {
                    page.notes = Some(notes);
                    cx.notify();
                }
            },
        );
    }

    fn watch(
        &mut self,
        sql: &'static str,
        read: &'static str,
        params: Vec<Value>,
        cancel: CancellationToken,
        cx: &mut Context<Self>,
        failed: fn(&mut Self) -> &mut bool,
        apply: impl Fn(&mut Self, Arc<[Value]>, &mut Context<Self>) + 'static,
    ) {
        const READ_RETRY: Duration = Duration::from_millis(500);
        const READ_RETRY_MAX: Duration = Duration::from_secs(30);

        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let mut watch: Option<QueryWatch> = None;
            let mut retry: Option<Duration> = None;
            while !cancel.is_cancelled() {
                let result = async {
                    let watch = match &mut watch {
                        Some(watch) => watch,
                        None => watch
                            .insert(runtime.watch_changes(sql.into(), vec![])?.receive().await?),
                    };
                    watch.snapshots.mark_unchanged();
                    while watch.errors.try_recv().is_ok() {}
                    if let Some(error) = watch.terminal_error() {
                        return Err(error);
                    }
                    runtime
                        .read_display_rows(cancel.clone(), read.into(), params.clone(), "title")?
                        .receive()
                        .await
                }
                .await;
                retry = match &result {
                    Ok(_)
                    | Err(
                        desktop_runtime::ServiceError::Unsupported(_)
                        | desktop_runtime::ServiceError::Closed
                        | desktop_runtime::ServiceError::Cancelled,
                    ) => None,
                    Err(_) => {
                        Some(retry.map_or(READ_RETRY, |delay| (delay * 2).min(READ_RETRY_MAX)))
                    }
                };
                let updated = this.update(cx, |this, cx| {
                    if cancel.is_cancelled() {
                        return;
                    }
                    let error = result.is_err();
                    if std::mem::replace(failed(this), error) != error {
                        cx.notify();
                    }
                    if let Ok(rows) = result {
                        apply(this, rows.into(), cx);
                    }
                });
                if updated.is_err() {
                    break;
                }
                let changed = async {
                    let open = match &mut watch {
                        Some(watch) => watch.snapshots.changed().await.is_ok(),
                        None => false,
                    };
                    if !open {
                        watch = None;
                        if retry.is_some() {
                            pending::<()>().await;
                        }
                    }
                    open
                };
                let next = select(changed.boxed(), cancel.cancelled().boxed());
                let woke = match retry {
                    Some(delay) => {
                        match select(next, cx.background_executor().timer(delay)).await {
                            Either::Left((woke, _)) => woke,
                            Either::Right(_) => continue,
                        }
                    }
                    None => next.await,
                };
                if !matches!(woke, Either::Left((true, _))) {
                    break;
                }
            }
        })
        .detach();
    }

    fn sync_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.effective_selection();
        let exists = match &selection {
            Some(Selection::Person(id)) => self.data.human(id).is_some(),
            Some(Selection::Organization(id)) => self.data.organization(id).is_some(),
            None => false,
        };
        let target = selection.filter(|_| exists);
        if self.page.selection() == target {
            self.finish_left_email(window, cx);
            if let Page::Person(page) = &mut self.page
                && let Some(human) = self.data.human(&page.id)
            {
                page.sync_fields(human, window, cx);
                if self.saving_entries == 0 {
                    page.sync_entries(human, window, cx);
                }
            }
            return;
        }
        self.finish_edits(cx);
        self.menu = false;
        self.prompt = false;
        self.scroll = ScrollHandle::new();
        self.cancel_notes_watch(cx);
        self.page = match target {
            Some(Selection::Person(id)) => {
                let human = self.data.human(&id).cloned().unwrap_or_default();
                let page = PersonPage::new(&human, window, cx);
                self.watch_notes(id, cx);
                Page::Person(Box::new(page))
            }
            Some(Selection::Organization(id)) => {
                let organization = self.data.organization(&id).cloned().unwrap_or_default();
                Page::Organization(OrganizationPage::new(&organization, cx))
            }
            None => Page::Empty,
        };
    }

    fn dismiss_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = false;
        if let Page::Person(page) = &mut self.page {
            page.notes_menu = false;
        }
        self.menu_focus.close(window, cx);
        cx.notify();
    }

    fn menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(MenuCommand::Dismiss) = self.menu_focus.key(event, 0, cx) {
            self.dismiss_menu(window, cx);
        }
    }

    fn header(
        &self,
        title: SharedString,
        badge: Option<AnyElement>,
        compact: impl IntoElement,
        read_only: bool,
        pinned: bool,
        avatar: bool,
        actions: Option<AnyElement>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let compact_identity = self.scroll.offset().y < px(0.);
        div()
            .flex_shrink_0()
            .flex()
            .gap_1()
            .pr_1()
            .pl_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap_x_3()
                    .child(
                        div()
                            .debug_selector(|| "contact-identity".into())
                            .flex_1()
                            .min_w(px(120.))
                            .h(px(48.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(compact_identity, |view| view.child(compact))
                            .child(
                                text_sm(div())
                                    .min_w_0()
                                    .truncate()
                                    .font(crate::ui::theme::heading_font())
                                    .child(title),
                            )
                            .children(badge)
                            .children(crate::platform::windows::title_bar_space()),
                    )
                    .children(actions),
            )
            .when(!read_only, |view| {
                let options = crate::i18n::t_resolved("Contact options", cx);
                view.child(
                    div()
                        .debug_selector(|| "contact-options".into())
                        .relative()
                        .self_start()
                        .mt(px(10.))
                        .child(
                            menu_trigger(
                                "contact-options",
                                "workspace/MoreHorizontalIcon.svg",
                                16.,
                                self.menu,
                                colors,
                            )
                            .a11y_button(options.text)
                            .a11y_language(options.locale)
                            .aria_expanded(self.menu)
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default()
                            })
                            .on_click(cx.listener(
                                |this, event, window, cx| {
                                    if this.menu {
                                        this.dismiss_menu(window, cx);
                                    } else if !this.menu_dismissal.closed_by(event) {
                                        this.menu = true;
                                        this.menu_focus.open(Self::dismiss_menu, window, cx);
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                        .when(self.menu, |view| {
                            view.child(dropdown(
                                true,
                                32.,
                                self.options_menu(pinned, avatar, colors, cx),
                            ))
                        }),
                )
            })
    }

    fn options_menu(
        &self,
        pinned: bool,
        avatar: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selection = self.page.selection();
        let (kind, id) = match selection {
            Some(Selection::Person(id)) => (Kind::Human, id),
            Some(Selection::Organization(id)) => (Kind::Organization, id),
            None => (Kind::Human, SharedString::default()),
        };
        let item = |id: &'static str, icon: &'static str, label: &'static str, danger: bool| {
            let resolved = crate::i18n::t_resolved(label, cx);
            let (color, hover) = if danger {
                (colors.alert_foreground, colors.alert)
            } else {
                (colors.popover_foreground, colors.accent)
            };
            div()
                .id(id)
                .a11y_menu_item(resolved.text)
                .a11y_language(resolved.locale)
                .h(px(32.))
                .px_3()
                .rounded(floating::inner_radius(floating::MENU_PADDING))
                .flex()
                .items_center()
                .gap_2()
                .text_sm()
                .line_height(px(20.))
                .text_color(color)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(
                    svg()
                        .path(icon)
                        .size(px(16.))
                        .flex_shrink_0()
                        .text_color(color),
                )
                .child(resolved.text)
        };
        let options = crate::i18n::t_resolved("Contact options", cx);
        let is_self = kind == Kind::Human && self.data.is_self(&id, &self.owner());
        let own_card = kind == Kind::Human && id == self.owner();
        let (pin_id, self_id, remove_id, delete_id) = (id.clone(), id.clone(), id.clone(), id);
        floating::ring(colors)
            .min_w(px(192.))
            .id(&self.menu_focus.handle)
            .a11y_group(gpui::Role::Menu, options.text)
            .a11y_language(options.locale)
            .track_focus(&self.menu_focus.handle)
            .on_key_down(cx.listener(Self::menu_key))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, event, window, cx| {
                this.dismiss_menu(window, cx);
                this.menu_dismissal.record(event);
            }))
            .child(
                floating::menu(colors)
                    .when(!own_card, |menu| {
                        menu.child(
                            item(
                                "contact-pin",
                                if pinned {
                                    "contacts/PinIconBold.svg"
                                } else {
                                    "workspace/PinIcon.svg"
                                },
                                if pinned { "Unpin" } else { "Pin" },
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.dismiss_menu(window, cx);
                                    this.toggle_pin(kind, pin_id.clone(), cx);
                                },
                            )),
                        )
                    })
                    .when(kind == Kind::Human, |menu| {
                        menu.child(
                            item(
                                "contact-menu-this-is-me",
                                if is_self {
                                    "product/CheckIcon.svg"
                                } else {
                                    "product/UserIcon.svg"
                                },
                                if is_self { "Not me" } else { "This is me" },
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.dismiss_menu(window, cx);
                                    this.set_self_human((!is_self).then(|| self_id.clone()), cx);
                                },
                            )),
                        )
                    })
                    .when(avatar, |menu| {
                        menu.child(
                            item(
                                "contact-remove-photo",
                                "contacts/CircleMinusIcon.svg",
                                "Remove photo",
                                false,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.dismiss_menu(window, cx);
                                    this.set_avatar(kind, remove_id.clone(), None, cx);
                                },
                            )),
                        )
                    })
                    .when(!own_card, |menu| {
                        menu.child(div().my_1().mx(px(-4.)).h(px(1.)).bg(colors.muted))
                            .child(
                                item("contact-delete", "chat/TrashIcon.svg", "Delete", true)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.dismiss_menu(window, cx);
                                        this.delete(kind, delete_id.clone(), cx);
                                    })),
                            )
                    }),
            )
    }

    fn avatar_upload(
        &self,
        kind: Kind,
        id: SharedString,
        avatar: gpui::Div,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let change_photo = crate::i18n::t_resolved("Change photo", cx);
        div()
            .id("change-photo")
            .a11y_button(change_photo.text)
            .a11y_language(change_photo.locale)
            .group("change-photo")
            .relative()
            .cursor_pointer()
            .child(avatar)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius::FULL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::rgba(0x00000066))
                    .opacity(0.)
                    .group_hover("change-photo", |style| style.opacity(1.))
                    .child(
                        svg()
                            .path("contacts/Camera01Icon.svg")
                            .size(px(20.))
                            .text_color(gpui::white()),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.upload_avatar(kind, id.clone(), cx)))
    }
}

fn avatar_data_url(bytes: &[u8]) -> anyhow::Result<String> {
    use base64::Engine;
    let image = image::load_from_memory(bytes)?;
    let side = image.width().min(image.height());
    anyhow::ensure!(side > 0, "image has no pixels");
    let square = image.crop_imm(
        (image.width() - side) / 2,
        (image.height() - side) / 2,
        side,
        side,
    );
    let output = side.min(256);
    let scaled = square
        .resize_exact(output, output, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let mut flat = image::RgbImage::new(output, output);
    for (x, y, pixel) in scaled.enumerate_pixels() {
        let alpha = pixel[3] as u32;
        let blend = |channel: u8| ((channel as u32 * alpha + 255 * (255 - alpha)) / 255) as u8;
        flat.put_pixel(
            x,
            y,
            image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95).encode_image(&flat)?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(jpeg)
    ))
}

impl Drop for Contacts {
    fn drop(&mut self) {
        self.watch_cancel.cancel();
        self.notes_cancel.cancel();
    }
}

impl Render for Contacts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_page(window, cx);
        let colors = theme(window);
        let content = match &self.page {
            Page::Person(_) => self.person(window, cx).into_any_element(),
            Page::Organization(_) => self.organization(window, cx).into_any_element(),
            Page::Empty => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(text_sm(div()).text_color(colors.muted_foreground).child(
                    match self.effective_selection() {
                        Some(Selection::Organization(_)) => {
                            crate::i18n::t("Select an organization to view details", cx)
                        }
                        _ => crate::i18n::t("Select a person to view details", cx),
                    },
                ))
                .children(crate::platform::windows::title_bar_strip(cx))
                .into_any_element(),
        };
        menu_page(div().track_focus(&self.focus), cx)
            .id("contacts-page")
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.secondary(cx)
                    && event.keystroke.key == "f"
                    && !event.prefer_character_input
                {
                    let list = this.list.clone();
                    list.update(cx, |list, cx| list.focus_search(window, cx));
                    cx.stop_propagation();
                }
            }))
            .child(content)
            .when(self.contacts_failed, |view| {
                view.child(load_error("contacts-load-error", "Contacts", colors, cx))
            })
            .when(self.notes_failed, |view| {
                view.child(load_error("notes-load-error", "Related Notes", colors, cx))
            })
    }
}

fn load_error(
    id: &'static str,
    source: &'static str,
    colors: Theme,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let problem = crate::i18n::t_resolved("Something went wrong", cx);
    let text = format!("{} · {}", crate::i18n::t(source, cx), problem.text);
    text_xs(div())
        .id(id)
        .debug_selector(move || id.into())
        .a11y_status_language(text.clone(), true, problem.locale)
        .px_3()
        .py_1()
        .text_color(colors.alert_foreground)
        .child(text)
}

pub(super) fn related_note_label(note: &RelatedNote, cx: &App) -> SharedString {
    if note.title.is_empty() {
        crate::i18n::t_shared("Untitled Note", cx)
    } else {
        note.title.clone()
    }
}

pub(super) fn red(shade: u32) -> Hsla {
    rgb(match shade {
        50 => RED_50,
        800 => RED_800,
        900 => RED_900,
        _ => RED_600,
    })
    .into()
}

pub(super) fn focus_input(
    input: &Entity<crate::ui::input::TextInput>,
    window: &mut Window,
    cx: &mut App,
) {
    use gpui::Focusable;
    input.focus_handle(cx).focus(window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn contacts_load_and_follow_changes_past_a_watchs_row_limit(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        let insert = |sql: &'static str| {
            let reply = runtime
                .submit(move |services| async move {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                        .execute(services.db.pool())
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })?;
                    Ok(())
                })
                .unwrap();
            block_on(reply.receive()).unwrap();
        };
        insert(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1001)
             INSERT INTO humans (id, name) SELECT 'h' || i, 'Person ' || i FROM n",
        );
        let view = cx.new(|cx| {
            let mut view = Contacts::new(runtime.clone(), cx);
            view.activate(cx);
            view
        });
        let humans =
            |cx: &mut gpui::TestAppContext| view.read_with(cx, |view, _| view.data.humans.len());
        let settle = |cx: &mut gpui::TestAppContext, count: usize| {
            for _ in 0..400 {
                cx.run_until_parked();
                if humans(cx) == count {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        settle(cx, 1001);
        assert_eq!(humans(cx), 1001);
        insert("INSERT INTO humans (id, name) VALUES ('h-new', 'Newcomer')");
        settle(cx, 1002);
        assert_eq!(humans(cx), 1002);
        view.read_with(cx, |view, _| assert!(!view.contacts_failed));
        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn clicking_an_open_menus_trigger_closes_it_instead_of_reopening() {
        let press = |x: f32| gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position: gpui::point(px(x), px(10.)),
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        let click = |x: f32| {
            gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
                down: press(x),
                up: gpui::MouseUpEvent {
                    button: gpui::MouseButton::Left,
                    position: gpui::point(px(x), px(10.)),
                    modifiers: Default::default(),
                    click_count: 1,
                },
            })
        };
        let mut dismissal = Dismissal::default();
        dismissal.record(&press(5.));
        assert!(dismissal.closed_by(&click(5.)));
        assert!(!dismissal.closed_by(&click(5.)));
        dismissal.record(&press(300.));
        assert!(!dismissal.closed_by(&click(5.)));
    }

    #[test]
    fn uploaded_photos_are_centred_square_jpegs_of_at_most_256_pixels() {
        let mut source = image::RgbaImage::new(600, 300);
        for (x, _, pixel) in source.enumerate_pixels_mut() {
            *pixel = image::Rgba([if x < 300 { 255 } else { 0 }, 0, 0, 0]);
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(source)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let url = avatar_data_url(&png).unwrap();
        let encoded = url.strip_prefix("data:image/jpeg;base64,").unwrap();
        use base64::Engine;
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (256, 256));
        assert!(
            decoded
                .get_pixel(128, 128)
                .0
                .iter()
                .all(|channel| *channel > 240)
        );
    }

    #[gpui::test]
    fn contacts_watch_retries_failed_read_and_clears_error(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        let view = cx.new(|cx| Contacts::new(runtime.clone(), cx));
        let cancel = CancellationToken::new();
        let watch_cancel = cancel.clone();
        view.update(cx, |contacts, cx| {
            contacts.watch(
                "SELECT EXISTS(SELECT 1 FROM humans) AS humans",
                "SELECT id, name FROM contacts_retry_probe",
                vec![],
                watch_cancel,
                cx,
                |this| &mut this.contacts_failed,
                |this, rows, cx| {
                    this.data = Arc::new(data::ContactsData {
                        humans: rows
                            .iter()
                            .map(|row| data::Human {
                                id: row["id"].as_str().unwrap_or_default().into(),
                                name: row["name"].as_str().unwrap_or_default().into(),
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    });
                    cx.notify();
                },
            );
        });

        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| view.contacts_failed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(view.read_with(cx, |view, _| view.contacts_failed));

        block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "CREATE TABLE contacts_retry_probe (id TEXT, name TEXT)".into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })?;
                    services
                        .executor
                        .execute(
                            "INSERT INTO contacts_retry_probe (id, name) VALUES ('c1', 'Recovered')"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(|error| {
                            desktop_runtime::ServiceError::Failed(error.to_string().into())
                        })?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        for step in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                !view.contacts_failed && view.data.humans.len() == 1
            }) {
                break;
            }
            if step % 20 == 19 {
                cx.executor().advance_clock(Duration::from_millis(500));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        view.read_with(cx, |view, _| {
            assert!(!view.contacts_failed);
            assert_eq!(view.data.humans.len(), 1);
            assert_eq!(view.data.humans[0].name, "Recovered");
        });
        cancel.cancel();
        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_unreadable_title_does_not_empty_or_freeze_related_notes(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        use crate::{
            test_support::wait_until,
            workspace::{navigation::Route, shell::tests::shortcut_workspace},
        };

        let sql = |runtime: &RuntimeHandle, sql: &str| {
            block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
        };
        let shows = |workspace: &Entity<crate::workspace::WorkspaceView>,
                     expected: [&str; 2],
                     cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_route(Route::Human("dana".into()), false, cx)
            });
            wait_until(cx.executor(), "the titles", || {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                workspace.read_with(cx, |workspace, cx| {
                    let contacts = workspace.contacts.as_ref().unwrap().read(cx);
                    matches!(&contacts.page, Page::Person(page) if page.id == "dana"
                    && page.notes.as_ref().is_some_and(|notes| {
                        notes.iter().map(|note| &*note.title).eq(expected)
                    })) && !contacts.notes_failed
                })
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        for statement in [
            "INSERT INTO humans(id,name) VALUES ('dana','Dana Whitfield')",
            "INSERT INTO sessions(id,title,created_at) VALUES
             ('healthy','Budget','2026-01-02T00:00:00Z'),
             ('damaged','Planning','2026-01-01T00:00:00Z')",
            "INSERT INTO session_participants(id,session_id,human_id,source)
             SELECT id,id,'dana','auto' FROM sessions",
        ] {
            sql(&runtime, statement);
        }
        shows(&workspace, ["Budget", "Planning"], window);
        for statement in [
            "UPDATE sessions SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id='damaged'",
            "UPDATE sessions SET title='Budget 예산' WHERE id='healthy'",
        ] {
            sql(&runtime, statement);
        }
        let refreshed = ["Budget 예산", "Planning \u{fffd}"];
        shows(&workspace, refreshed, window);
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        shows(&workspace, refreshed, window);
        let stored = sql(
            &runtime,
            "SELECT hex(title) AS title FROM sessions WHERE id='damaged'",
        );
        assert_eq!(stored[0]["title"], "506C616E6E696E6720FF");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn switching_contacts_clears_a_failed_notes_watch_error(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        let (view, cx) = cx.add_window_view(|_, cx| Contacts::new(runtime.clone(), cx));
        let run_sql = |sql: &str| {
            let sql = sql.to_owned();
            block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(sql, vec![])
                            .await
                            .map_err(|error| {
                                desktop_runtime::ServiceError::Failed(error.to_string().into())
                            })
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };

        run_sql("ALTER TABLE session_participants RENAME TO session_participants_hidden");
        view.update_in(cx, |contacts, window, cx| {
            contacts.data = Arc::new(data::ContactsData {
                humans: vec![
                    data::Human {
                        id: "p1".into(),
                        name: "First".into(),
                        ..Default::default()
                    },
                    data::Human {
                        id: "p2".into(),
                        name: "Second".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            });
            contacts.select(Some(Selection::Person("p1".into())), cx);
            contacts.sync_page(window, cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |contacts, _| contacts.notes_failed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(view.read_with(cx, |contacts, _| contacts.notes_failed));

        run_sql("ALTER TABLE session_participants_hidden RENAME TO session_participants");
        view.update_in(cx, |contacts, window, cx| {
            contacts.select(Some(Selection::Person("p2".into())), cx);
            contacts.sync_page(window, cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |contacts, _| {
                matches!(
                    &contacts.page,
                    Page::Person(page) if page.id.as_ref() == "p2" && page.notes.is_some()
                ) && !contacts.notes_failed
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        view.read_with(cx, |contacts, _| {
            assert!(!contacts.notes_failed);
            assert!(matches!(
                &contacts.page,
                Page::Person(page) if page.id.as_ref() == "p2" && page.notes.is_some()
            ));
        });
        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_load_error_stays_in_the_window_while_a_contact_is_open(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(runtime.shutdown()).unwrap();

        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut view = Contacts::new(runtime, cx);
            view.data = Arc::new(data::ContactsData {
                humans: vec![data::Human {
                    id: "p1".into(),
                    name: "Alice".into(),
                    ..Default::default()
                }],
                organizations: vec![data::Organization {
                    id: "o1".into(),
                    name: "Example".into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            view.select(Some(Selection::Organization("o1".into())), cx);
            view.activate(cx);
            view
        });
        let window = gpui::size(px(500.), px(500.));
        cx.simulate_resize(window);

        for selection in [
            Selection::Organization("o1".into()),
            Selection::Person("p1".into()),
        ] {
            view.update(cx, |contacts, cx| {
                contacts.select(Some(selection.clone()), cx)
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert_eq!(
                view.read_with(cx, |contacts, _| contacts.page.selection()),
                Some(selection.clone())
            );
            let error = cx
                .debug_bounds("contacts-load-error")
                .expect("the load error should be mounted");
            assert!(
                error.bottom() <= window.height,
                "{selection:?}: {error:?} is below the window"
            );
        }
    }

    #[gpui::test]
    fn contacts_this_is_me_button_sets_switches_clears_and_updates_on_delete(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        block_on(
            runtime
                .submit(|services| async move {
                    sqlx::raw_sql(
                        "INSERT INTO humans (id, name) VALUES
                           ('p1', 'Alice'),
                           ('p2', 'Bob');",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
                    .map(|_| ())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut view = Contacts::new(runtime.clone(), cx);
            view.activate(cx);
            view
        });
        cx.simulate_resize(gpui::size(px(640.), px(480.)));

        let settle = |cx: &mut gpui::VisualTestContext,
                      done: &dyn Fn(&mut gpui::VisualTestContext) -> bool| {
            for _ in 0..400 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.run_until_parked();
                if done(cx) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("contacts state did not settle");
        };

        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| contacts.data.humans.len() == 2)
        });
        view.update(cx, |contacts, cx| {
            contacts.select(Some(Selection::Person("p1".into())), cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("contact-self-badge").is_none());

        let button = cx
            .debug_bounds("contact-this-is-me")
            .expect("This is me button should be mounted");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| {
                contacts.data.self_human_id.as_deref() == Some("p1")
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("contact-self-badge").is_some());

        view.update(cx, |contacts, cx| {
            contacts.select(Some(Selection::Person("p2".into())), cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("contact-self-badge").is_none());
        let button = cx.debug_bounds("contact-this-is-me").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| {
                contacts.data.self_human_id.as_deref() == Some("p2")
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("contact-self-badge").is_some());

        let button = cx.debug_bounds("contact-this-is-me").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| contacts.data.self_human_id.is_none())
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("contact-self-badge").is_none());

        let button = cx.debug_bounds("contact-this-is-me").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| {
                contacts.data.self_human_id.as_deref() == Some("p2")
            })
        });
        view.update(cx, |contacts, cx| {
            contacts.delete(Kind::Human, "p2".into(), cx);
        });
        settle(cx, &|cx| {
            view.read_with(cx, |contacts, _| {
                contacts.data.humans.len() == 1 && contacts.data.self_human_id.is_none()
            })
        });

        drop(view);
        block_on(runtime.shutdown()).unwrap();
    }
}
