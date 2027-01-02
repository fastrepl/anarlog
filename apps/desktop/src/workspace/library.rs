use std::{cell::RefCell, collections::HashSet, rc::Rc, sync::Arc};

use crate::ui::a11y::Accessible;
use crate::ui::components::{BUTTON_HEIGHT, Button, ButtonVariant};
use chrono::{Datelike, Utc};
use chrono_tz::Tz;
use desktop_runtime::{LibraryPage, MeetingKind, SessionId};
use gpui::{
    Bounds, Context, EventEmitter, FocusHandle, Hsla, ListAlignment, ListOffset, ListState, Pixels,
    Render, Window, canvas, div, linear_color_stop, linear_gradient, list, prelude::*, px, svg,
};

use super::resource_list::{MenuItem, native_context_menu};
pub(super) use super::timeline::folder_label;
use super::timeline::{self, EventWindow, Row, Source, Timeline, local_time};
use crate::application::lock;
use crate::meeting::{
    live::{LiveState, SessionMode},
    widgets::{dancing_sticks, spinner as spinner_icon},
};
use crate::ui::theme::{Theme, monospace_font, radius, theme};

mod marquee;
use marquee::{Marquee, UpcomingRows};

const LABEL_HEIGHT: f32 = 16.;
const SECTION_GAP: f32 = 24.;
const FADE_HEIGHT: f32 = 28.;
const BAR_VEIL: f32 = 0.75;
const SCROLL_TOP_DURATION: std::time::Duration = std::time::Duration::from_millis(250);
const NOTE_ROW_HEIGHT: f32 = 54.;
const ICON_SIZE: f32 = 16.;
const ICON_GAP: f32 = 10.;
const BULK_ROWS: usize = 64;

pub struct LibraryView {
    page: Arc<LibraryPage>,
    events: EventWindow,
    timeline: Timeline,
    keys: Vec<RowKey>,
    selection: Selection,
    marquee: Option<Marquee>,
    upcoming_rows: Rc<RefCell<UpcomingRows>>,
    active: Option<SessionId>,
    recording: HashSet<SessionId>,
    opening: Option<Arc<str>>,
    scroll: ListState,
    focus: FocusHandle,
    title_row: Option<(Pixels, Pixels)>,
    banner: Option<gpui::AnyElement>,
    bottom_inset: Pixels,
    top_focus: FocusHandle,
    calendar_focus: FocusHandle,
    scrolling_to_top: Option<(std::time::Instant, Pixels)>,
    menu: Option<NoteMenu>,
    menu_index: usize,
    use_24_hour_time: bool,
    timezone: Option<Tz>,
    show_folder: bool,
    show_tags: bool,
    meetings_only: bool,
    centring: Option<(usize, f32, bool)>,
    reveal_active: bool,
    _locale_subscription: gpui::Subscription,
}

#[derive(Clone)]
struct NoteMenu {
    position: gpui::Point<gpui::Pixels>,
    ids: Arc<[SessionId]>,
    bulk: bool,
    event: Option<(Arc<str>, Arc<str>)>,
    lock: Option<&'static str>,
}

impl NoteMenu {
    fn labels(&self, cx: &gpui::App) -> Vec<String> {
        if let Some((_, series)) = &self.event {
            return super::timeline::event_menu_labels_for(
                !series.is_empty(),
                crate::i18n::current_locale(cx),
            );
        }
        if self.bulk {
            let count = self.ids.len().to_string();
            vec![crate::i18n::tf(
                "Delete Selected ({sessionCount})",
                &[("sessionCount", count.as_str())],
                cx,
            )]
        } else {
            vec![
                crate::i18n::t("Open in New Window", cx).to_owned(),
                if cfg!(target_os = "macos") {
                    crate::i18n::t("Show in Finder", cx)
                } else {
                    crate::i18n::t("Show in folder", cx)
                }
                .to_owned(),
            ]
            .into_iter()
            .chain(self.lock.map(String::from))
            .chain([crate::i18n::t("Delete Note", cx).to_owned()])
            .collect()
        }
    }
}

#[derive(Clone)]
pub enum OpenNote {
    Current(SessionId),
    Window(SessionId),
    Reveal(SessionId),
    Delete(Arc<[SessionId]>),
    DeleteSelected(Arc<[SessionId]>),
    Move {
        ids: Arc<[SessionId]>,
        folder: Arc<str>,
        create: bool,
    },
    Event(Arc<str>),
    Ignore(anlg_db_app::IgnoredCalendarItemKind, Arc<str>),
    Calendar,
    StopListening(SessionId),
}
impl EventEmitter<OpenNote> for LibraryView {}

#[derive(Clone, Default)]
struct Selection {
    ids: HashSet<SessionId>,
    anchor: Option<SessionId>,
    cursor: Option<SessionId>,
}

impl Selection {
    fn click(&mut self, id: SessionId, visible: &[SessionId], additive: bool, range: bool) {
        self.cursor = Some(id.clone());
        if range
            && let Some(from) = self
                .anchor
                .as_ref()
                .and_then(|anchor| visible.iter().position(|id| id == anchor))
            && let Some(to) = visible.iter().position(|item| item == &id)
        {
            if !additive {
                self.ids.clear();
            }
            self.ids
                .extend(visible[from.min(to)..=from.max(to)].iter().cloned());
            return;
        }
        if additive {
            if !self.ids.remove(&id) {
                self.ids.insert(id.clone());
            }
        } else {
            self.ids.clear();
            if range {
                self.ids.insert(id.clone());
            }
        }
        self.anchor = Some(id);
    }
}

#[derive(Clone, PartialEq)]
enum RowKey {
    Heading(Arc<str>),
    Session(SessionId),
    Event(Arc<str>),
    Section(Arc<str>),
    Upcoming(Vec<RowKey>),
}

fn row_keys(timeline: &Timeline, page: &LibraryPage, events: &EventWindow) -> Vec<RowKey> {
    let item = |item: usize| match timeline.items[item].source {
        Source::Session(index) => RowKey::Session(page.items[index].id.clone()),
        Source::Event(index) => RowKey::Event(events.events[index].id.clone()),
    };
    timeline
        .rows
        .iter()
        .map(|row| match row {
            Row::Section { label, .. } => RowKey::Section(label.clone()),
            Row::Upcoming => RowKey::Upcoming(
                timeline
                    .upcoming
                    .iter()
                    .flatten()
                    .flat_map(|day| {
                        std::iter::once(RowKey::Heading(day.date.to_string().into()))
                            .chain(day.items.iter().map(|&index| item(index)))
                    })
                    .collect(),
            ),
            Row::Heading { label, .. } => RowKey::Heading(label.clone()),
            Row::Item { item: index } => item(*index),
        })
        .collect()
}

impl LibraryView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let max_viewport_height = cx
            .displays()
            .iter()
            .map(|display| display.bounds().size.height / crate::zoom::STEPS[0])
            .max()
            .unwrap_or(px(256.));
        let scroll = ListState::new(0, ListAlignment::Top, max_viewport_height);
        let entity = cx.entity().downgrade();
        scroll.set_scroll_handler(move |_, _, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.scrolling_to_top = None;
                cx.notify()
            });
        });
        let locale_subscription =
            cx.observe_global::<crate::i18n::LocaleState>(|this, cx| this.rebuild(true, cx));
        Self {
            page: Arc::new(LibraryPage {
                items: Arc::from([]),
                offset: 0,
                has_more: false,
            }),
            events: EventWindow::default(),
            timeline: Timeline::default(),
            keys: Vec::new(),
            selection: Selection::default(),
            marquee: None,
            upcoming_rows: Rc::default(),
            active: None,
            recording: HashSet::new(),
            opening: None,
            scroll,
            focus: cx.focus_handle(),
            title_row: None,
            banner: None,
            bottom_inset: px(0.),
            top_focus: cx.focus_handle().tab_stop(true),
            calendar_focus: cx.focus_handle().tab_stop(true),
            scrolling_to_top: None,
            menu: None,
            menu_index: 0,
            use_24_hour_time: false,
            timezone: None,
            show_folder: true,
            show_tags: false,
            meetings_only: true,
            centring: None,
            reveal_active: false,
            _locale_subscription: locale_subscription,
        }
    }

    pub fn set_clock(
        &mut self,
        use_24_hour_time: bool,
        timezone: Option<Tz>,
        cx: &mut Context<Self>,
    ) {
        if (self.use_24_hour_time, self.timezone) != (use_24_hour_time, timezone) {
            self.use_24_hour_time = use_24_hour_time;
            self.timezone = timezone;
            self.rebuild(false, cx);
        }
    }

    pub fn set_metadata(&mut self, show_folder: bool, show_tags: bool, cx: &mut Context<Self>) {
        if (self.show_folder, self.show_tags) != (show_folder, show_tags) {
            self.show_folder = show_folder;
            self.show_tags = show_tags;
            self.scroll.remeasure_items(0..self.keys.len());
            cx.notify();
        }
    }

    pub fn set_meetings_only(&mut self, meetings_only: bool, cx: &mut Context<Self>) {
        if self.meetings_only != meetings_only {
            self.meetings_only = meetings_only;
            self.rebuild(false, cx);
        }
    }

    pub fn set_title_row(&mut self, title_row: Option<(Pixels, Pixels)>, cx: &mut Context<Self>) {
        if self.title_row != title_row {
            self.title_row = title_row;
            cx.notify();
        }
    }

    pub(super) fn set_bottom_inset(&mut self, inset: Pixels) {
        self.bottom_inset = inset;
    }

    pub(super) fn set_banner(&mut self, banner: Option<gpui::AnyElement>) {
        self.banner = banner;
    }

    pub fn set_page(&mut self, page: Arc<LibraryPage>, cx: &mut Context<Self>) {
        let before = self.marquee.as_mut().map(|marquee| &mut marquee.before.ids);
        for ids in std::iter::once(&mut self.selection.ids).chain(before) {
            ids.retain(|id| page.items.iter().any(|item| &item.id == id));
        }
        if page.offset != self.page.offset {
            self.timeline = Timeline::default();
        }
        self.page = page;
        self.rebuild(true, cx);
    }

    pub fn set_events(&mut self, events: EventWindow, cx: &mut Context<Self>) {
        if self.events != events {
            self.events = events;
            self.rebuild(false, cx);
        }
    }

    pub fn upcoming_range(&self) -> (chrono::NaiveDate, chrono::DateTime<Utc>) {
        timeline::upcoming_range(Utc::now(), self.timezone)
    }

    pub fn tick(&mut self, cx: &mut Context<Self>) -> std::time::Duration {
        self.rebuild(false, cx);
        self.timeline.next_refresh()
    }

    pub fn is_empty(&self) -> bool {
        self.timeline.rows.is_empty()
    }

    fn rebuild(&mut self, remeasure: bool, cx: &mut Context<Self>) {
        let events = self.events.clone();
        let active = self.active.as_ref();
        let recording = &self.recording;
        let timeline = timeline::build_for_locale(
            &self.page.items,
            &events,
            Utc::now(),
            self.timezone,
            crate::i18n::current_locale(cx),
            self.meetings_only,
            |id| active == Some(id) || recording.contains(id),
        );
        let keys = row_keys(&timeline, &self.page, &events);
        let top = self.scroll.logical_scroll_top();
        let at_top = top.item_ix <= 1 && top.offset_in_item == px(0.);
        let old = &self.keys;
        let prefix = old.iter().zip(&keys).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(keys[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let (replaced, inserted) = (prefix..old.len() - suffix, keys.len() - prefix - suffix);
        let moved = |at: ListOffset| {
            if at.item_ix < replaced.start {
                at
            } else if at.item_ix >= replaced.end {
                ListOffset {
                    item_ix: at.item_ix - replaced.len() + inserted,
                    ..at
                }
            } else {
                ListOffset {
                    item_ix: replaced.start,
                    offset_in_item: px(0.),
                }
            }
        };
        if let Some(marquee) = &mut self.marquee {
            let at = marquee.origin;
            let same = old.get(at.item_ix).and_then(|row| {
                keys.iter().position(|key| {
                    key == row || matches!((key, row), (RowKey::Upcoming(_), RowKey::Upcoming(_)))
                })
            });
            marquee.origin = same.map_or_else(|| moved(at), |item_ix| ListOffset { item_ix, ..at });
        }
        if self.timeline.rows.is_empty() || inserted > BULK_ROWS {
            self.scroll
                .reset_with_uniform_height(keys.len(), px(NOTE_ROW_HEIGHT));
            if !old.is_empty() {
                self.scroll.scroll_to(moved(top));
            }
        } else {
            if !replaced.is_empty() || inserted > 0 {
                self.scroll.splice(replaced, inserted);
            }
            if remeasure {
                self.scroll.remeasure_items(0..keys.len());
            }
        }
        if at_top {
            self.scroll.scroll_to(ListOffset::default());
        }
        self.keys = keys;
        self.timeline = timeline;
        if self.reveal_active {
            self.reveal_active_row();
        }
        cx.notify();
    }

    pub fn set_active(&mut self, active: Option<SessionId>, cx: &mut Context<Self>) {
        self.marquee = None;
        if self.active != active {
            self.active = active;
            self.reveal_active = self.active.is_some();
            self.rebuild(false, cx);
        }
    }

    fn reveal_active_row(&mut self) {
        if let Some(row) = self.active.as_ref().and_then(|id| {
            let shows = |key: &RowKey| matches!(key, RowKey::Session(row) if row == id);
            self.keys.iter().position(|key| match key {
                RowKey::Upcoming(keys) => keys.iter().any(shows),
                key => shows(key),
            })
        }) {
            self.reveal_active = false;
            self.reveal_row(row);
        }
    }

    fn reveal_row(&mut self, row: usize) {
        let viewport = self.viewport();
        let margin = px(12.);
        let visible = self.scroll.bounds_for_item(row).is_some_and(|item| {
            item.top() >= viewport.top() && item.bottom() <= viewport.bottom() - margin
        });
        if !visible {
            self.scroll_row_to(row, 0.45);
        }
    }

    pub fn opening(&self) -> bool {
        self.opening.is_some()
    }

    pub fn set_opening(&mut self, event: Option<Arc<str>>, cx: &mut Context<Self>) {
        if self.opening != event {
            self.opening = event;
            cx.notify();
        }
    }

    pub fn set_recording(&mut self, id: SessionId, active: bool, cx: &mut Context<Self>) {
        let changed = if active {
            self.recording.insert(id)
        } else {
            self.recording.remove(&id)
        };
        if changed {
            self.rebuild(false, cx);
        }
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if !self.selection.ids.is_empty() {
            self.selection = Selection::default();
            cx.notify();
        }
    }

    fn open_menu(&mut self, menu: NoteMenu, window: &Window, cx: &mut Context<Self>) {
        let items: Vec<MenuItem> = menu.labels(cx).into_iter().map(MenuItem::new).collect();
        let (position, chosen) = (menu.position, menu.clone());
        if !native_context_menu(position, &items, window, cx, move |this, index, _, cx| {
            this.menu = Some(chosen);
            this.menu_action(index, cx);
        }) {
            self.menu = Some(menu);
            self.menu_index = 0;
        }
        cx.notify();
    }

    fn menu_action(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        if let Some((tracking, series)) = menu.event {
            use anlg_db_app::IgnoredCalendarItemKind;
            match index {
                0 => cx.emit(OpenNote::Ignore(IgnoredCalendarItemKind::Events, tracking)),
                1 => cx.emit(OpenNote::Ignore(IgnoredCalendarItemKind::Series, series)),
                _ => {}
            }
        } else if !menu.ids.is_empty() {
            match (menu.bulk, index) {
                (false, 0) => cx.emit(OpenNote::Window(menu.ids[0].clone())),
                (false, 1) => cx.emit(OpenNote::Reveal(menu.ids[0].clone())),
                (false, 2) if menu.lock.is_some() => {
                    super::note_lock::toggle_from_menu(menu.ids[0].clone(), cx)
                }
                (false, 2 | 3) => cx.emit(OpenNote::Delete(menu.ids)),
                (true, 0) => cx.emit(OpenNote::DeleteSelected(menu.ids)),
                _ => {}
            }
        }
        cx.notify();
    }

    fn selected_ids(&self) -> Arc<[SessionId]> {
        self.visible_sessions()
            .into_iter()
            .filter(|id| self.selection.ids.contains(id))
            .collect()
    }

    fn visible_sessions(&self) -> Vec<SessionId> {
        self.timeline
            .order()
            .filter_map(|item| match self.timeline.items[item].source {
                Source::Session(index) => Some(self.page.items[index].id.clone()),
                Source::Event(_) => None,
            })
            .collect()
    }

    fn scroll_row_to(&mut self, row: usize, ratio: f32) {
        self.scroll.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        self.centring = Some((row, ratio, false));
    }

    fn centre_row(&mut self, window: &mut Window) {
        match self.centring.take() {
            Some((row, ratio, false)) => {
                self.centring = Some((row, ratio, true));
                window.request_animation_frame();
            }
            Some((row, ratio, true)) => {
                if let Some(bounds) = self.scroll.bounds_for_item(row) {
                    let viewport = self.viewport();
                    self.scroll.scroll_by(
                        bounds.top() + bounds.size.height * 0.5
                            - viewport.top()
                            - viewport.size.height * ratio,
                    );
                }
            }
            None => {}
        }
    }

    fn viewport(&self) -> Bounds<Pixels> {
        let mut viewport = self.scroll.viewport_bounds();
        viewport.size.height = (viewport.size.height - self.bottom_inset).max(px(0.));
        viewport
    }

    fn remaining_scroll(&self) -> Pixels {
        let last = self
            .keys
            .len()
            .checked_sub(1)
            .and_then(|row| self.scroll.bounds_for_item(row));
        if let Some(last) = last {
            return last.bottom() - self.viewport().bottom();
        }
        let offset = -self.scroll.scroll_px_offset_for_scrollbar().y;
        self.scroll.max_offset_for_scrollbar().y + self.bottom_inset - offset
    }

    fn render_row(
        &mut self,
        row: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = theme(window);
        match self.timeline.rows.get(row).cloned() {
            None => div().into_any_element(),
            Some(Row::Section { .. } | Row::Heading { .. }) if row == 0 => div().into_any_element(),
            Some(Row::Section { label, locale }) => label_row(label.clone(), colors)
                .id(("timeline-section", row))
                .a11y_heading(gpui::SharedString::from(label), 2)
                .a11y_language(locale)
                .block_mouse_except_scroll()
                .into_any_element(),
            Some(Row::Upcoming) => self.upcoming_card(colors, window, cx),
            Some(Row::Heading { label, locale }) => label_row(label.clone(), colors)
                .id(("timeline-heading", row))
                .a11y_heading(gpui::SharedString::from(label), 2)
                .when_some(locale, |heading, locale| heading.a11y_language(locale))
                .block_mouse_except_scroll()
                .into_any_element(),
            Some(Row::Item { item }) => self.render_item(item, colors, cx),
        }
    }

    fn clock(&self, at: chrono::DateTime<Utc>) -> String {
        local_time(at, self.timezone)
            .format(if self.use_24_hour_time {
                "%H:%M"
            } else {
                "%-I:%M %p"
            })
            .to_string()
    }

    fn upcoming_card(
        &mut self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let dark = crate::ui::theme::is_dark(window);
        let days = self.timeline.upcoming.clone().unwrap_or_default();
        let card = div()
            .id("upcoming")
            .a11y_group(gpui::Role::List, crate::i18n::t("Upcoming", cx))
            .w_full()
            .flex()
            .flex_col()
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.border)
            .bg(if dark { colors.muted } else { colors.card });
        if days.is_empty() {
            let none = crate::i18n::t_resolved(
                if self.meetings_only {
                    "No upcoming meetings"
                } else {
                    "No upcoming events"
                },
                cx,
            );
            return card
                .child(
                    div()
                        .id("upcoming-none")
                        .a11y_text(none.text)
                        .a11y_language(none.locale)
                        .px_4()
                        .py_3()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(colors.muted_foreground)
                        .child(none.text),
                )
                .into_any_element();
        }
        let today =
            local_time(self.timeline.now.unwrap_or_else(Utc::now), self.timezone).date_naive();
        let text_system = cx.text_system();
        let number_font = text_system.resolve_font(&gpui::Font {
            weight: crate::ui::theme::MEDIUM,
            ..gpui::font(crate::ui::theme::system_font(cx))
        });
        let number_size = gpui::rems(1.5).to_pixels(window.rem_size());
        let number_line = px(28.);
        let cap_height = text_system.cap_height(number_font, number_size);
        let digit_lift = if cap_height > px(0.) {
            let line = window.pixel_snap(number_line);
            let ascent = text_system.ascent(number_font, number_size);
            let descent = -text_system.descent(number_font, number_size);
            let baseline = (line - ascent - descent) / 2. + ascent;
            window.pixel_snap(baseline) - window.pixel_snap((line + cap_height) / 2.)
        } else {
            px(0.)
        };
        let measured = self.upcoming_rows.clone();
        let card = card.relative().child(
            canvas(
                move |bounds, _, _| {
                    *measured.borrow_mut() = UpcomingRows {
                        top: bounds.top(),
                        rows: Vec::new(),
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );
        card.children(days.into_iter().enumerate().map(|(index, day)| {
            let measured = self.upcoming_rows.clone();
            let ids: Vec<_> = day
                .items
                .iter()
                .map(|&item| match self.timeline.items[item].source {
                    Source::Session(index) => Some(self.page.items[index].id.clone()),
                    Source::Event(_) => None,
                })
                .collect();
            let date = day.date;
            let (name, caption) = upcoming_date(date, today);
            div()
                .id(("upcoming-day", index))
                .a11y_group(gpui::Role::Group, name)
                .flex()
                .gap_2()
                .p_2()
                .when(index > 0, |row| {
                    row.border_t_1().border_color(colors.border)
                })
                .child(
                    div()
                        .w(px(76.))
                        .h(px(44.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .pl(px(1.))
                        .child(
                            div()
                                .size(px(40.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_2xl()
                                .line_height(number_line)
                                .font_weight(crate::ui::theme::MEDIUM)
                                .map(|number| {
                                    if date == today {
                                        number
                                            .rounded(radius::FULL)
                                            .bg(colors.today)
                                            .text_color(colors.today_foreground)
                                    } else {
                                        number.text_color(colors.foreground)
                                    }
                                })
                                .child(
                                    div()
                                        .relative()
                                        .when(date == today, |number| number.top(-digit_lift))
                                        .child(date.day().to_string()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .text_xs()
                                .line_height(px(14.))
                                .text_color(colors.muted_foreground)
                                .children(caption),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .on_children_prepainted(move |bounds, _, _| {
                            measured.borrow_mut().rows.extend(
                                ids.iter()
                                    .zip(bounds)
                                    .filter_map(|(id, bounds)| Some((id.clone()?, bounds))),
                            )
                        })
                        .children(
                            day.items
                                .iter()
                                .map(|&item| self.upcoming_entry(item, colors, cx)),
                        ),
                )
        }))
        .into_any_element()
    }

    fn upcoming_entry(
        &mut self,
        item: usize,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let entry = self.timeline.items[item].clone();
        let (id, title, color, all_day, session) = match entry.source {
            Source::Session(index) => {
                let session = &self.page.items[index];
                (
                    gpui::SharedString::from(session.id.0.clone()),
                    session.title.clone(),
                    super::calendar::parse_color(&session.event_color),
                    session.event_all_day,
                    Some(session.id.clone()),
                )
            }
            Source::Event(index) => {
                let event = &self.events.events[index];
                (
                    gpui::SharedString::from(format!("event-{}", event.id)),
                    event.title.clone(),
                    super::calendar::parse_color(&event.color),
                    event.all_day,
                    None,
                )
            }
        };
        let time = match (entry.start, entry.end) {
            _ if all_day => String::new(),
            (Some(start), Some(end)) if end > start => {
                format!("{} – {}", self.clock(start), self.clock(end))
            }
            (Some(start), _) => self.clock(start),
            _ => String::new(),
        };
        let opening = match entry.source {
            Source::Event(index) => self.opening.as_ref() == Some(&self.events.events[index].id),
            Source::Session(_) => false,
        };
        let mode = session
            .as_ref()
            .map(|id| LiveState::mode(cx, id))
            .unwrap_or_default();
        let live = match LiveState::global(cx) {
            Some(_) => mode == SessionMode::Active,
            None => session
                .as_ref()
                .is_some_and(|id| self.recording.contains(id)),
        };
        let amplitude = session
            .as_ref()
            .zip(LiveState::global(cx))
            .and_then(|(id, state)| state.read(cx).session(id).map(|live| live.amplitude))
            .unwrap_or_default()
            .max(0.25);
        let selected = session
            .as_ref()
            .is_some_and(|id| self.selection.ids.contains(id) || self.active.as_ref() == Some(id));
        let spinner = opening || !live && mode == SessionMode::Finalizing;
        let lock_glyph = session
            .as_ref()
            .and_then(|id| super::note_lock::glyph(id, colors.muted_foreground, cx));
        let cursor = session.is_some() && self.selection.cursor == session;
        let untitled = crate::i18n::t("Untitled", cx);
        let label = [
            if title.is_empty() { untitled } else { &title },
            &time,
            if lock_glyph.is_some() {
                crate::i18n::t("Locked note", cx)
            } else {
                ""
            },
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        let content = div()
            .id(id)
            .a11y_row(label, selected)
            .when(cursor, |view| view.aria_active_descendant())
            .h(px(44.))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .rounded(radius::LG)
            .cursor_pointer()
            .when(!selected, |view| {
                view.hover(|style| style.bg(colors.accent.opacity(0.5)))
            })
            .when(selected, |view| view.bg(colors.accent))
            .child(
                div()
                    .w(px(3.))
                    .h(px(28.))
                    .flex_shrink_0()
                    .rounded(radius::FULL)
                    .bg(color.unwrap_or(colors.border)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.foreground)
                            .truncate()
                            .child(if title.is_empty() {
                                crate::i18n::t_shared("Untitled", cx)
                            } else {
                                gpui::SharedString::from(title.clone())
                            }),
                    )
                    .when(!time.is_empty(), |view| {
                        view.child(
                            div()
                                .font_family(monospace_font(cx))
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .truncate()
                                .child(time),
                        )
                    }),
            )
            .when_some(lock_glyph, |view, glyph| view.child(glyph))
            .when(spinner, |view| {
                view.child(spinner_icon(
                    "upcoming-finalizing",
                    14.,
                    colors.muted_foreground,
                ))
            })
            .when_some(session.clone().filter(|_| live), |view, session| {
                let stop_recording = crate::i18n::t_resolved("Stop recording", cx);
                view.child(
                    div()
                        .id("upcoming-live-stop")
                        .a11y_button(stop_recording.text)
                        .a11y_language(stop_recording.locale)
                        .relative()
                        .size_5()
                        .flex_shrink_0()
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|style| style.bg(colors.destructive.opacity(0.15)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(OpenNote::StopListening(session.clone()));
                        }))
                        .child(
                            div()
                                .group_hover("upcoming-live-item", |style| style.invisible())
                                .child(dancing_sticks(
                                    "upcoming-live",
                                    amplitude,
                                    colors.alert_foreground,
                                    (13., 14.),
                                    (2., 2.),
                                )),
                        )
                        .child(
                            div()
                                .absolute()
                                .invisible()
                                .group_hover("upcoming-live-item", |style| style.visible())
                                .child(
                                    svg()
                                        .path("meeting/SquareIcon.svg")
                                        .size(px(10.))
                                        .text_color(colors.alert_foreground),
                                ),
                        ),
                )
            });
        self.interactive(content, entry.source, title, cx)
            .group("upcoming-live-item")
            .into_any_element()
    }

    fn interactive(
        &self,
        view: gpui::Stateful<gpui::Div>,
        source: Source,
        title: Arc<str>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let session = match source {
            Source::Session(index) => Some(self.page.items[index].id.clone()),
            Source::Event(_) => None,
        };
        let event_ids = match source {
            Source::Event(index) => Some(&self.events.events[index])
                .filter(|event| !event.tracking.is_empty())
                .map(|event| (event.tracking.clone(), event.series.clone())),
            Source::Session(_) => None,
        };
        view.when_some(session.clone(), |view, session| {
            view.on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    let ids = this.selected_ids();
                    let bulk = !ids.is_empty();
                    let menu = NoteMenu {
                        position: event.position,
                        ids: if bulk {
                            ids
                        } else {
                            vec![session.clone()].into()
                        },
                        bulk,
                        event: None,
                        lock: super::note_lock::menu_row(&session, cx)
                            .filter(|_| !bulk)
                            .map(|(_, label, _)| label),
                    };
                    this.open_menu(menu, window, cx);
                    cx.stop_propagation();
                }),
            )
        })
        .when_some(session, |view, session| {
            view.on_drag(
                crate::editor::drop::SessionDrag::localized(session, &title, cx),
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            )
        })
        .when_some(event_ids, |view, event_ids| {
            view.on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    let menu = NoteMenu {
                        position: event.position,
                        ids: Arc::from([]),
                        bulk: false,
                        event: Some(event_ids.clone()),
                        lock: None,
                    };
                    this.open_menu(menu, window, cx);
                    cx.stop_propagation();
                }),
            )
        })
        .on_click(
            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                this.focus.focus(window, cx);
                let id = match source {
                    Source::Session(index) => this.page.items[index].id.clone(),
                    Source::Event(index) => {
                        if event.click_count() == 1 {
                            cx.emit(OpenNote::Event(this.events.events[index].id.clone()));
                        }
                        return;
                    }
                };
                let modifiers = event.modifiers();
                let visible = this.visible_sessions();
                this.selection.click(
                    id.clone(),
                    &visible,
                    modifiers.secondary(cx),
                    modifiers.shift,
                );
                if !modifiers.secondary(cx) && !modifiers.shift {
                    if event.click_count() == 2 {
                        cx.emit(OpenNote::Window(id));
                    } else if event.click_count() == 1 {
                        match super::note_lock::reveal_first(&id, cx) {
                            Some(revealed) => cx
                                .spawn(async move |this, cx| {
                                    if revealed.await {
                                        let _ =
                                            this.update(cx, |_, cx| cx.emit(OpenNote::Current(id)));
                                    }
                                })
                                .detach(),
                            None => cx.emit(OpenNote::Current(id)),
                        }
                    }
                }
                cx.notify();
            }),
        )
    }

    fn render_item(
        &mut self,
        item: usize,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let entry = self.timeline.items[item].clone();
        let now = self.timeline.now.unwrap_or_else(Utc::now);
        let today = local_time(now, self.timezone).date_naive();
        let all_day = match entry.source {
            Source::Session(index) => self.page.items[index].event_all_day,
            Source::Event(index) => self.events.events[index].all_day,
        };
        let time = timeline::item_time(
            &entry,
            all_day,
            self.timezone,
            today.year(),
            self.use_24_hour_time,
        );
        let event_opening = match entry.source {
            Source::Event(index) => self.opening.as_ref() == Some(&self.events.events[index].id),
            Source::Session(_) => false,
        };
        let (id, title, folder, tags, session) = match entry.source {
            Source::Session(index) => {
                let session = &self.page.items[index];
                (
                    gpui::SharedString::from(session.id.0.clone()),
                    session.title.clone(),
                    if self.show_folder {
                        folder_label(&session.folder_path)
                    } else {
                        String::new()
                    },
                    if self.show_tags {
                        session.tag_line.clone()
                    } else {
                        Arc::default()
                    },
                    Some(session.id.clone()),
                )
            }
            Source::Event(index) => {
                let event = &self.events.events[index];
                (
                    gpui::SharedString::from(format!("event-{}", event.id)),
                    event.title.clone(),
                    String::new(),
                    Arc::default(),
                    None,
                )
            }
        };
        let mode = session
            .as_ref()
            .map(|id| LiveState::mode(cx, id))
            .unwrap_or_default();
        let live = match LiveState::global(cx) {
            Some(_) => mode == SessionMode::Active,
            None => session
                .as_ref()
                .is_some_and(|id| self.recording.contains(id)),
        };
        let amplitude = session
            .as_ref()
            .zip(LiveState::global(cx))
            .and_then(|(id, state)| state.read(cx).session(id).map(|live| live.amplitude))
            .unwrap_or_default()
            .max(0.25);
        let selected = session
            .as_ref()
            .is_some_and(|id| self.selection.ids.contains(id) || self.active.as_ref() == Some(id));
        let spinner = event_opening || !selected && !live && mode == SessionMode::Finalizing;
        let lock_glyph = session
            .as_ref()
            .and_then(|id| super::note_lock::glyph(id, colors.muted_foreground, cx));
        let (icon, kind) = match entry.source {
            Source::Session(index) => {
                let session = &self.page.items[index];
                let open = lock_glyph.is_none()
                    && lock::note_access(&session.id, cx) == lock::NoteAccess::Open;
                match session.meeting_kind.filter(|_| open) {
                    Some(kind) => {
                        let (icon, label) = meeting_kind(kind);
                        (icon, Some(label))
                    }
                    None if session.has_event => ("Calendar03Icon", None),
                    None => ("FileTextIcon", None),
                }
            }
            Source::Event(_) => ("Calendar03Icon", None),
        };
        let lock_right = if live { 40. } else { 12. } + if spinner { 22. } else { 0. };
        let line = |text: &str| gpui::SharedString::from(text.replace('\n', " "));
        let extra_rows = usize::from(!folder.is_empty()) + usize::from(!tags.is_empty());
        let untitled = crate::i18n::t("Untitled", cx);
        let locked_note = crate::i18n::t("Locked note", cx);
        let label = [
            folder.as_str(),
            if title.is_empty() { untitled } else { &title },
            kind.map_or("", |kind| crate::i18n::t(kind, cx)),
            &time,
            &tags,
            if lock_glyph.is_some() {
                locked_note
            } else {
                ""
            },
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        let cursor = session.is_some() && self.selection.cursor == session;
        let secondary = if live {
            colors.destructive_foreground
        } else {
            colors.muted_foreground
        };
        let lines = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .when(!folder.is_empty(), |view| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .flex_shrink_0()
                        .h(px(16.))
                        .mb_1()
                        .gap(px(4.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(secondary)
                        .child(
                            svg()
                                .path("workspace/Folder01Icon.svg")
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(secondary),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(line(&folder)),
                        ),
                )
            })
            .child(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(if title.is_empty() {
                        crate::i18n::t_shared("Untitled", cx)
                    } else {
                        line(&title)
                    }),
            )
            .when(!time.is_empty(), |view| {
                view.child(
                    div()
                        .font_family(monospace_font(cx))
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(secondary)
                        .child(time),
                )
            })
            .when(!tags.is_empty(), |view| {
                view.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .h(px(16.))
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(secondary)
                        .mt_0p5()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(line(&tags)),
                )
            });
        let content = self
            .interactive(div().id(id), entry.source, title.clone(), cx)
            .a11y_row(label, selected)
            .when(cursor, |view| view.aria_active_descendant())
            .w_full()
            .min_w_0()
            .h(px(NOTE_ROW_HEIGHT + 18. * extra_rows as f32))
            .flex()
            .gap(px(ICON_GAP))
            .px_3()
            .py_2()
            .when(!folder.is_empty(), |view| view.pt_1())
            .when(live, |view| view.pr_10())
            .when(lock_glyph.is_some(), |view| view.pr(px(lock_right + 22.)))
            .cursor_pointer()
            .rounded(radius::LG)
            .overflow_hidden()
            .when(!selected && !live, |view| {
                view.hover(|style| style.bg(colors.accent.opacity(0.5)))
            })
            .when(selected, |view| view.bg(colors.accent))
            .when(live, |view| {
                view.bg(colors.destructive)
                    .text_color(colors.destructive_foreground)
                    .hover(|style| style.bg(colors.destructive.opacity(0.9)))
            })
            .child(
                super::resource_list::icon(icon, ICON_SIZE, secondary)
                    .mt(px(if folder.is_empty() { 2. } else { 24. })),
            )
            .child(lines);
        div()
            .w_full()
            .relative()
            .group("sidebar-live-item")
            .child(content)
            .when_some(lock_glyph, |view, glyph| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(px(lock_right))
                        .flex()
                        .items_center()
                        .child(glyph),
                )
            })
            .when(spinner, |view| {
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_3()
                        .flex()
                        .items_center()
                        .child(spinner_icon(
                            "sidebar-finalizing",
                            14.,
                            colors.muted_foreground,
                        )),
                )
            })
            .when_some(session.clone().filter(|_| live), |view, session| {
                let white = gpui::white();
                let stop_recording = crate::i18n::t_resolved("Stop recording", cx);
                view.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_3()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .id("sidebar-live-stop")
                                .a11y_button(stop_recording.text)
                                .a11y_language(stop_recording.locale)
                                .size_5()
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(white.opacity(0.8))
                                .hover(|style| style.bg(white.opacity(0.15)).text_color(white))
                                .cursor_pointer()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(OpenNote::StopListening(session.clone()));
                                }))
                                .child(
                                    div()
                                        .group_hover("sidebar-live-item", |style| style.invisible())
                                        .child(dancing_sticks(
                                            "sidebar-live",
                                            amplitude,
                                            white.opacity(0.8),
                                            (13., 14.),
                                            (2., 2.),
                                        )),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .invisible()
                                        .group_hover("sidebar-live-item", |style| style.visible())
                                        .child(
                                            svg()
                                                .path("meeting/SquareIcon.svg")
                                                .size(px(10.))
                                                .text_color(white),
                                        ),
                                ),
                        ),
                )
            })
            .into_any_element()
    }

    pub(super) fn header_height(&self) -> Pixels {
        self.title_row
            .map_or(px(40.), |(height, _)| height.max(BUTTON_HEIGHT))
    }

    fn title_label(&self, colors: Theme) -> Option<gpui::AnyElement> {
        let top = self.scroll.logical_scroll_top();
        let passed = top.item_ix.saturating_sub(usize::from(
            top.offset_in_item < px(SECTION_GAP + LABEL_HEIGHT),
        ));
        let (index, label) = self.timeline.label_for(passed)?;
        let text = section_label(label.clone(), colors);
        if index > 0 {
            return Some(text.into_any_element());
        }
        let locale = match &self.timeline.rows[index] {
            Row::Section { locale, .. } => Some(*locale),
            Row::Heading { locale, .. } => *locale,
            Row::Upcoming | Row::Item { .. } => None,
        };
        Some(
            text.id("timeline-title")
                .a11y_heading(gpui::SharedString::from(label.clone()), 2)
                .when_some(locale, |heading, locale| heading.a11y_language(locale))
                .into_any_element(),
        )
    }

    fn shows_scroll_top(&self) -> bool {
        if let Some(Row::Upcoming) = self.timeline.rows.get(1) {
            return self.scroll.item_is_above_viewport(1) == Some(true);
        }
        let screen = self.viewport().size.height;
        screen > px(0.) && -self.scroll.scroll_px_offset_for_scrollbar().y > screen
    }

    fn scroll_to_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx.reduce_motion() {
            self.scroll.scroll_to(ListOffset::default());
        } else {
            let offset = -self.scroll.scroll_px_offset_for_scrollbar().y;
            self.scrolling_to_top = Some((cx.background_executor().now(), offset));
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn step_scroll_to_top(&mut self, window: &Window, cx: &gpui::App) {
        let Some((start, distance)) = self.scrolling_to_top else {
            return;
        };
        let elapsed = cx
            .background_executor()
            .now()
            .saturating_duration_since(start);
        let progress = elapsed.as_secs_f32() / SCROLL_TOP_DURATION.as_secs_f32();
        if progress >= 1. {
            self.scrolling_to_top = None;
            self.scroll.scroll_to(ListOffset::default());
            return;
        }
        let goal = distance * (1. - progress).powi(3);
        self.scroll
            .scroll_by(goal + self.scroll.scroll_px_offset_for_scrollbar().y);
        window.request_animation_frame();
    }

    fn title_band(&self, colors: Theme, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let height = self.header_height();
        let scroll_top = self.shows_scroll_top();
        let top = (
            "timeline-scroll-top",
            crate::i18n::t_resolved("Scroll to top", cx),
            "workspace/ArrowUp02Icon.svg",
            &self.top_focus,
        );
        let calendar = (
            "open-calendar",
            crate::i18n::t_resolved("Open calendar", cx),
            "workspace/Calendar03Icon.svg",
            &self.calendar_focus,
        );
        let ((id, label, icon, focus), (_, other, other_icon, hidden)) = if scroll_top {
            (top, calendar)
        } else {
            (calendar, top)
        };
        if hidden.is_focused(window) {
            self.focus.focus(window, cx);
        }
        let ring = focus.is_focused(window) && window.last_input_was_keyboard();
        let content = |text: &'static str, icon: &'static str| {
            div()
                .max_w_full()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().min_w_0().truncate().child(text))
                .child(
                    svg()
                        .path(icon)
                        .size(px(14.))
                        .text_color(colors.muted_foreground),
                )
        };
        let button = Button::new(id, ButtonVariant::Raised, &colors)
            .still()
            .debug_selector(|| id.into())
            .max_w_full()
            .a11y_button(label.text)
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(content(label.text, icon))
                    .child(content(other.text, other_icon).h_0().invisible()),
            )
            .a11y_language(label.locale)
            .track_focus(focus)
            .when(ring, |button| button.border_color(colors.ring))
            .block_mouse_except_scroll()
            .on_click(cx.listener(move |this, _, window, cx| {
                if scroll_top {
                    this.scroll_to_top(window, cx);
                } else {
                    cx.emit(OpenNote::Calendar);
                }
            }));
        div()
            .debug_selector(|| "home-header".into())
            .relative()
            .h(height)
            .flex_shrink_0()
            .pr_2()
            .flex()
            .items_center()
            .block_mouse_except_scroll()
            .when_some(self.title_row, |row, (_, inset)| {
                row.pl(inset)
                    .child(crate::platform::windows::title_area().absolute().inset_0())
            })
            .child(div().flex_1().min_w_0().children(self.title_label(colors)))
            .child(button)
    }

    fn header_focus(&self) -> &FocusHandle {
        if self.shows_scroll_top() {
            &self.top_focus
        } else {
            &self.calendar_focus
        }
    }

    pub(super) fn at_tab_edge(&self, back: bool, window: &Window) -> bool {
        let edge = if back {
            self.header_focus()
        } else {
            &self.focus
        };
        self.menu.is_none() && edge.is_focused(window)
    }

    pub(super) fn focus_header(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let header = self.header_focus();
        let reachable = self.menu.is_none() && header.is_rendered(window);
        if reachable {
            header.focus(window, cx);
        }
        reachable
    }

    fn tab_to_header(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.menu.is_some()
        {
            return;
        }
        let header = self.header_focus();
        let next = if header.is_focused(window) {
            &self.focus
        } else if self.focus.is_focused(window) {
            header
        } else {
            return;
        };
        next.focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }
}

fn meeting_kind(kind: MeetingKind) -> (&'static str, &'static str) {
    match kind {
        MeetingKind::OneOnOne => ("MessageMultiple01Icon", "1:1"),
        MeetingKind::TeamSync => ("UsersIcon", "Team sync"),
        MeetingKind::Interview => ("UserSearch01Icon", "Interview"),
        MeetingKind::Planning => ("KanbanIcon", "Planning"),
        MeetingKind::CustomerCall => ("HandshakeIcon", "Customer call"),
        MeetingKind::DesignReview => ("PaletteIcon", "Design review"),
        MeetingKind::Presentation => ("Presentation01Icon", "Presentation"),
    }
}

fn label_row(label: Arc<str>, colors: Theme) -> gpui::Div {
    section_label(label, colors).pt(px(SECTION_GAP)).pb_2()
}

fn section_label(label: Arc<str>, colors: Theme) -> gpui::Div {
    div()
        .pl_3()
        .truncate()
        .text_xs()
        .line_height(px(LABEL_HEIGHT))
        .font(crate::ui::theme::heading_font())
        .text_color(colors.muted_foreground)
        .child(gpui::SharedString::from(label))
}

fn upcoming_date(date: chrono::NaiveDate, today: chrono::NaiveDate) -> (String, Vec<String>) {
    let next_year = date >= today + chrono::Months::new(12);
    let name = date
        .format(if next_year {
            "%A, %B %-d, %Y"
        } else {
            "%A, %B %-d"
        })
        .to_string();
    let name = if date == today {
        format!("Today, {name}")
    } else {
        name
    };
    let names_month = (date.year(), date.month()) != (today.year(), today.month())
        || date >= today + chrono::Days::new(timeline::UPCOMING_DAYS);
    let caption = names_month
        .then(|| date.format("%b").to_string())
        .into_iter()
        .chain([date.format("%a").to_string()])
        .chain(next_year.then(|| date.format("%Y").to_string()))
        .collect();
    (name, caption)
}

fn fade(color: Hsla, top: bool) -> gpui::Div {
    let (from, to) = if top {
        (color, color.opacity(0.))
    } else {
        (color.opacity(0.), color)
    };
    div().h(px(FADE_HEIGHT)).bg(linear_gradient(
        180.,
        linear_color_stop(from, 0.),
        linear_color_stop(to, 1.),
    ))
}

impl Render for LibraryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.centre_row(window);
        self.step_scroll_to_top(window, cx);
        self.update_marquee(window, cx);
        let colors = theme(window);
        let remaining = self.remaining_scroll();
        let scroll = self.scroll.clone();
        let library = cx.entity();
        let scroll_top = self.shows_scroll_top();
        let title_row = self.title_band(colors, window, cx);
        let banner = self.banner.take();
        let timeline = div()
            .id("timeline")
            .a11y_group(gpui::Role::List, "Timeline")
            .w_full()
            .flex_1()
            .min_h_0()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.marquee_dragging() {
                    if event.keystroke.key == "escape" {
                        this.cancel_marquee(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                if let Some(menu) = &this.menu {
                    let count = menu.labels(cx).len();
                    match event.keystroke.key.as_str() {
                        "escape" => this.menu = None,
                        "down" => this.menu_index = (this.menu_index + 1) % count,
                        "up" => this.menu_index = (this.menu_index + count - 1) % count,
                        "enter" => this.menu_action(this.menu_index, cx),
                        _ => return,
                    }
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key == "delete" || event.keystroke.key == "backspace" {
                    let ids = this.selected_ids();
                    if !ids.is_empty() {
                        cx.emit(OpenNote::DeleteSelected(ids));
                    }
                    cx.stop_propagation();
                    return;
                }
                if matches!(event.keystroke.key.as_str(), "up" | "down") {
                    let visible = this.visible_sessions();
                    if visible.is_empty() {
                        return;
                    }
                    let anchor = this
                        .selection
                        .cursor
                        .as_ref()
                        .and_then(|id| visible.iter().position(|item| item == id));
                    let index = match (event.keystroke.key.as_str(), anchor) {
                        ("up", Some(index)) => index.saturating_sub(1),
                        (_, Some(index)) => (index + 1).min(visible.len() - 1),
                        _ => 0,
                    };
                    this.selection.click(
                        visible[index].clone(),
                        &visible,
                        false,
                        event.keystroke.modifiers.shift,
                    );
                    if !event.keystroke.modifiers.shift {
                        cx.emit(OpenNote::Current(visible[index].clone()));
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.keystroke.key == "enter" {
                    if let Some(id) = this.selection.anchor.clone() {
                        cx.emit(OpenNote::Current(id));
                    }
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.modifiers.secondary(cx) && event.keystroke.key == "a" {
                    this.selection.ids = this.visible_sessions().into_iter().collect();
                    cx.stop_propagation();
                    cx.notify();
                } else if event.keystroke.key == "escape" && !this.selection.ids.is_empty() {
                    this.clear_selection(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                list(
                    self.scroll.clone(),
                    cx.processor(move |this, row: usize, window, cx| {
                        this.render_row(row, window, cx)
                    }),
                )
                .size_full()
                .pb(self.bottom_inset),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        if library.read(cx).shows_scroll_top() != scroll_top {
                            let library = library.entity_id();
                            cx.defer(move |cx| cx.notify(library));
                        }
                        let scrolled = -scroll.scroll_px_offset_for_scrollbar().y;
                        (scrolled > px(0.)).then(|| {
                            let mut fade = fade(colors.card, true)
                                .debug_selector(|| "home-top-fade".into())
                                .opacity((scrolled / px(FADE_HEIGHT)).min(1.))
                                .w_full()
                                .into_any_element();
                            fade.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                            fade
                        })
                    },
                    |_, fade, window, cx| {
                        if let Some(mut fade) = fade {
                            fade.paint(window, cx);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(FADE_HEIGHT)),
            )
            .when(remaining > px(12.), |view| {
                view.child(
                    fade(colors.card.opacity(BAR_VEIL), false)
                        .h(px(FADE_HEIGHT) + self.bottom_inset)
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0(),
                )
            })
            .when_some(self.menu.clone(), |view, menu| {
                view.child(gpui::deferred(
                    gpui::anchored()
                        .position(menu.position)
                        .snap_to_window()
                        .child(
                            div()
                                .id("note-context-menu")
                                .role(gpui::Role::Menu)
                                .w(px(224.))
                                .p_1()
                                .rounded(radius::LG)
                                .bg(colors.card)
                                .border_1()
                                .border_color(colors.border)
                                .shadow_lg()
                                .occlude()
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    this.menu = None;
                                    cx.notify();
                                }))
                                .children(menu.labels(cx).into_iter().enumerate().map(
                                    |(index, label)| {
                                        div()
                                            .id(index)
                                            .h(px(30.))
                                            .px_3()
                                            .rounded(radius::FULL)
                                            .flex()
                                            .items_center()
                                            .text_sm()
                                            .cursor_pointer()
                                            .when(index == self.menu_index, |view| {
                                                view.bg(colors.accent)
                                            })
                                            .hover(|style| style.bg(colors.accent))
                                            .a11y_menu_item(label.clone())
                                            .child(label)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.menu_action(index, cx);
                                            }))
                                    },
                                )),
                        ),
                ))
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(Self::tab_to_header))
            .child(title_row)
            .when_some(banner, |view, banner| {
                view.child(div().pt_2().flex_shrink_0().child(banner))
            })
            .child(timeline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn pressing_the_top_edge_of_open_calendar_still_opens_it(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        let opened = std::rc::Rc::new(std::cell::Cell::new(false));
        let _subscription = cx.update(|_, cx| {
            let opened = opened.clone();
            cx.subscribe(&library, move |_, event, _| {
                opened.set(matches!(event, OpenNote::Calendar))
            })
        });
        let button = cx.debug_bounds("open-calendar").unwrap();
        let edge = gpui::point(button.center().x, button.top() + px(0.5));
        let modifiers = gpui::Modifiers::none();
        cx.simulate_mouse_down(edge, gpui::MouseButton::Left, modifiers);
        cx.simulate_mouse_up(edge, gpui::MouseButton::Left, modifiers);
        assert!(opened.get());
    }

    #[gpui::test]
    fn the_home_header_button_stays_whole_reachable_and_pressable(cx: &mut gpui::TestAppContext) {
        use crate::workspace::{
            navigation::Route,
            shell::tests::{settle, shortcut_workspace},
        };

        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("zoom.json"), "3").unwrap();
        cx.set_global(crate::zoom::Zoom::load(directory.path().join("zoom.json")));
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let notes = "WITH RECURSIVE day(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM day WHERE n<60)
            INSERT INTO sessions(id,title,created_at)
            SELECT 'note-'||n,'Note '||n,strftime('%Y-%m-%dT%H:%M:%SZ','now','-'||n||' days') FROM day";
        futures::executor::block_on(runtime.read_rows(notes.into(), vec![]).unwrap().receive())
            .unwrap();
        let library = workspace.read_with(window, |workspace, _| workspace.library.clone());
        settle(window, |cx| {
            library.read_with(cx, |library, _| library.visible_sessions().len() == 60)
        });
        let route = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _| workspace.current_route())
        };
        let press = |key: &'static str, cx: &mut gpui::VisualTestContext| {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
        };

        for tab in ["tab", "shift-tab"] {
            press(tab, window);
            press("enter", window);
            assert_eq!(route(window), Route::Calendar, "{tab}");
            workspace.update_in(window, |workspace, window, cx| {
                workspace.open_route(Route::Home, false, cx);
                workspace.focus.focus(window, cx);
            });
            window.run_until_parked();
        }

        library.update(window, |library, cx| {
            library.set_active(Some(SessionId("note-60".into())), cx)
        });
        window.run_until_parked();
        window.update(|window, cx| window.draw(cx).clear(cx));
        let header = window.debug_bounds("home-header").unwrap();
        let button = window.debug_bounds("timeline-scroll-top").unwrap();
        assert!(button.top() >= px(0.) && button.bottom() <= header.bottom());
        let edge = gpui::point(button.center().x, button.top() + px(0.5));
        let modifiers = gpui::Modifiers::none();
        window.simulate_mouse_down(edge, gpui::MouseButton::Left, modifiers);
        window.simulate_mouse_up(edge, gpui::MouseButton::Left, modifiers);
        assert!(library.read_with(window, |library, _| library.scrolling_to_top.is_some()));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn opening_a_note_scrolls_only_a_hidden_timeline_row_into_view(cx: &mut gpui::TestAppContext) {
        let items: Vec<desktop_runtime::SessionSummary> = (0..60)
            .map(|day| {
                let at: Arc<str> = (Utc::now() - chrono::Duration::days(day + 1))
                    .to_rfc3339()
                    .into();
                desktop_runtime::SessionSummary {
                    id: SessionId(format!("note-{day}").into()),
                    title: format!("Note {day}").into(),
                    updated_at: at.clone(),
                    created_at: at,
                    folder_path: "".into(),
                    tag_line: "".into(),
                    event_start: "".into(),
                    event_end: "".into(),
                    event_all_day: false,
                    event_color: "".into(),
                    has_event: false,
                    has_content: false,
                    meeting_kind: None,
                }
            })
            .collect();
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(280.), px(400.)));
        let page = |count: usize| {
            Arc::new(LibraryPage {
                items: items[..count].to_vec().into(),
                offset: 0,
                has_more: false,
            })
        };
        library.update(cx, |library, cx| library.set_page(page(59), cx));
        cx.run_until_parked();
        let offset = |cx: &mut gpui::VisualTestContext| {
            library.read_with(cx, |library, _| library.scroll.logical_scroll_top())
        };
        let top = offset(cx);
        library.update(cx, |library, cx| {
            library.set_active(Some(SessionId("note-2".into())), cx)
        });
        cx.run_until_parked();
        assert_eq!(offset(cx), top, "a visible row stays put");
        let assert_shown = |id: &str, cx: &mut gpui::VisualTestContext| {
            library.read_with(cx, |library, _| {
                let row = library
                    .keys
                    .iter()
                    .position(|key| matches!(key, RowKey::Session(row) if row.0.as_ref() == id))
                    .unwrap();
                let viewport = library.scroll.viewport_bounds();
                let bounds = library.scroll.bounds_for_item(row).unwrap();
                assert!(
                    bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom(),
                    "{id} is in view"
                );
            });
        };
        library.update(cx, |library, cx| {
            library.set_active(Some(SessionId("note-58".into())), cx)
        });
        cx.run_until_parked();
        assert!(
            offset(cx).item_ix > top.item_ix,
            "a hidden row scrolls into view"
        );
        assert_shown("note-58", cx);
        library.update(cx, |library, cx| {
            library.set_active(Some(SessionId("note-2".into())), cx);
            library.set_active(Some(SessionId("note-59".into())), cx);
        });
        cx.run_until_parked();
        library.update(cx, |library, cx| library.set_page(page(60), cx));
        cx.run_until_parked();
        assert_shown("note-59", cx);
    }

    #[gpui::test]
    fn the_top_fade_shows_only_while_rows_are_hidden_above(cx: &mut gpui::TestAppContext) {
        let now = Utc::now();
        let notes: Vec<_> = (0..30)
            .map(|day| {
                note(
                    &format!("note-{day}"),
                    now - chrono::Duration::days(day + 1),
                )
            })
            .collect();
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(500.), px(400.)));
        let show = |count: usize, cx: &mut gpui::VisualTestContext| {
            let page = Arc::new(LibraryPage {
                items: notes[..count].into(),
                offset: 0,
                has_more: false,
            });
            library.update(cx, |library, cx| library.set_page(page, cx));
            cx.run_until_parked();
        };
        let wheel = |y: f32, cx: &mut gpui::VisualTestContext| {
            cx.simulate_event(gpui::ScrollEvent {
                position: gpui::point(px(140.), px(200.)),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(y))),
                ..Default::default()
            });
            cx.run_until_parked();
        };
        let faded = |cx: &mut gpui::VisualTestContext| cx.debug_bounds("home-top-fade").is_some();

        show(30, cx);
        assert!(!faded(cx), "first load");
        wheel(-90., cx);
        assert!(faded(cx), "scrolled");
        wheel(5000., cx);
        assert!(!faded(cx), "back at the top");
        wheel(-90., cx);
        cx.simulate_resize(gpui::size(px(500.), px(6000.)));
        assert!(!faded(cx), "a taller window shows every row");

        show(0, cx);
        library.update(cx, |library, cx| {
            library.set_active(Some(SessionId("note-2".into())), cx)
        });
        show(3, cx);
        assert!(!faded(cx), "opening a note in a list that fits");
    }

    #[gpui::test]
    fn the_header_button_swaps_in_place_as_upcoming_leaves_and_returns(
        cx: &mut gpui::TestAppContext,
    ) {
        let now = Utc::now();
        let notes: Vec<_> = (0..30)
            .map(|day| {
                note(
                    &format!("note-{day}"),
                    now - chrono::Duration::days(day + 1),
                )
            })
            .collect();
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::default());
        });
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(500.), px(400.)));
        library.update(cx, |library, cx| {
            library.set_events(
                EventWindow {
                    connected: true,
                    ..EventWindow::default()
                },
                cx,
            );
            library.set_page(
                Arc::new(LibraryPage {
                    items: notes.into(),
                    offset: 0,
                    has_more: false,
                }),
                cx,
            );
        });
        cx.run_until_parked();
        let wheel = |y: Pixels, cx: &mut gpui::VisualTestContext| {
            cx.simulate_event(gpui::ScrollEvent {
                position: gpui::point(px(140.), px(200.)),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), y)),
                ..Default::default()
            });
            cx.run_until_parked();
        };
        for locale in ["en", "de", "ko"] {
            cx.update(|_, cx| cx.set_global(crate::i18n::LocaleState::new(locale)));
            cx.run_until_parked();
            let calendar = cx.debug_bounds("open-calendar").unwrap();
            let card = library.read_with(cx, |library, _| {
                library.scroll.bounds_for_item(1).unwrap().size.height
            });
            wheel(px(1.) - card, cx);
            assert!(cx.debug_bounds("open-calendar").is_some(), "{locale}");
            wheel(px(-1.), cx);
            assert!(cx.debug_bounds("open-calendar").is_none(), "{locale}");
            assert_eq!(cx.debug_bounds("timeline-scroll-top"), Some(calendar));
            wheel(px(1.), cx);
            assert_eq!(cx.debug_bounds("open-calendar"), Some(calendar));
            wheel(px(5000.), cx);
        }
        wheel(px(-200.), cx);
        assert!(cx.debug_bounds("timeline-scroll-top").is_some());
        cx.simulate_resize(gpui::size(px(500.), px(6000.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("open-calendar").is_some());
    }

    #[gpui::test]
    fn a_note_added_after_scrolling_back_to_the_top_is_visible(cx: &mut gpui::TestAppContext) {
        let now = Utc::now();
        let notes: Vec<_> = (0..30)
            .map(|day| {
                note(
                    &format!("note-{day}"),
                    now - chrono::Duration::days(day + 1),
                )
            })
            .collect();
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(280.), px(400.)));
        let set_page = |notes: &[desktop_runtime::SessionSummary],
                        cx: &mut gpui::VisualTestContext| {
            let page = Arc::new(LibraryPage {
                items: notes.into(),
                offset: 0,
                has_more: false,
            });
            library.update(cx, |library, cx| library.set_page(page, cx));
            cx.run_until_parked();
        };
        set_page(&notes[1..], cx);
        for lines in [-20., 40.] {
            cx.simulate_event(gpui::ScrollEvent {
                position: gpui::point(px(140.), px(200.)),
                delta: gpui::ScrollDelta::Lines(gpui::point(0., lines)),
                ..Default::default()
            });
            cx.run_until_parked();
        }
        set_page(&notes, cx);
        library.read_with(cx, |library, _| {
            let row = library
                .keys
                .iter()
                .position(|key| matches!(key, RowKey::Session(row) if row.0.as_ref() == "note-0"))
                .unwrap();
            let top = library.scroll.bounds_for_item(row).map(|row| row.top());
            assert_eq!(top, Some(library.scroll.viewport_bounds().top()));
        });
    }

    #[gpui::test]
    fn one_wheel_event_scrolls_its_whole_distance_past_rows_not_drawn_yet(
        cx: &mut gpui::TestAppContext,
    ) {
        let items: Vec<desktop_runtime::SessionSummary> = (0..700)
            .map(|day| {
                let at: Arc<str> = (Utc::now() - chrono::Duration::days(day + 1))
                    .to_rfc3339()
                    .into();
                desktop_runtime::SessionSummary {
                    id: SessionId(format!("note-{day}").into()),
                    title: format!("Note {day}").into(),
                    updated_at: at.clone(),
                    created_at: at,
                    folder_path: "".into(),
                    tag_line: "".into(),
                    event_start: "".into(),
                    event_end: "".into(),
                    event_all_day: false,
                    event_color: "".into(),
                    has_event: false,
                    has_content: false,
                    meeting_kind: None,
                }
            })
            .collect();
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(280.), px(400.)));
        let set_page = |count: usize, cx: &mut gpui::VisualTestContext| {
            library.update(cx, |library, cx| {
                library.set_page(
                    Arc::new(LibraryPage {
                        items: items[..count].to_vec().into(),
                        offset: 0,
                        has_more: false,
                    }),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        set_page(0, cx);
        set_page(500, cx);
        cx.simulate_event(gpui::ScrollEvent {
            position: gpui::point(px(140.), px(200.)),
            delta: gpui::ScrollDelta::Lines(gpui::point(0., -96.)),
            ..Default::default()
        });
        cx.run_until_parked();
        let top = |cx: &mut gpui::VisualTestContext| {
            library.read_with(cx, |library, _| library.scroll.logical_scroll_top())
        };
        let scrolled = top(cx);
        assert!(
            scrolled.item_ix >= 18,
            "the list stopped at row {}",
            scrolled.item_ix
        );
        set_page(700, cx);
        assert_eq!(top(cx), scrolled);
    }

    #[test]
    fn upcoming_marks_today_and_names_only_another_month() {
        let date = |year, month, day| chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let today = date(2026, 12, 30);
        let words = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| part.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            upcoming_date(today, today),
            ("Today, Wednesday, December 30".into(), words(&["Wed"]))
        );
        assert_eq!(
            upcoming_date(date(2026, 12, 31), today),
            ("Thursday, December 31".into(), words(&["Thu"]))
        );
        assert_eq!(
            upcoming_date(date(2027, 1, 2), today),
            ("Saturday, January 2".into(), words(&["Jan", "Sat"]))
        );
    }

    #[test]
    fn a_date_past_the_usual_days_names_its_month_and_a_distant_one_its_year() {
        let date = |year, month, day| chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let today = date(2026, 12, 1);
        let caption = |date| upcoming_date(date, today).1.join(" ");
        assert_eq!(caption(date(2026, 12, 4)), "Fri");
        assert_eq!(caption(date(2026, 12, 5)), "Dec Sat");
        assert_eq!(caption(date(2027, 11, 30)), "Nov Tue");
        assert_eq!(
            upcoming_date(date(2027, 12, 1), today),
            (
                "Wednesday, December 1, 2027".into(),
                vec!["Dec".into(), "Wed".into(), "2027".into()]
            )
        );
    }

    #[test]
    fn opening_a_note_sets_the_range_anchor_without_selecting_it_for_deletion() {
        let ids = ["a", "b", "c"].map(|id| SessionId(id.into()));
        let mut selection = Selection::default();
        selection.click(ids[0].clone(), &ids, false, false);
        assert!(selection.ids.is_empty());
        selection.click(ids[2].clone(), &ids, false, true);
        assert_eq!(selection.ids, HashSet::from(ids.clone()));
        selection.click(ids[1].clone(), &ids, false, false);
        assert!(selection.ids.is_empty());
        assert_eq!(selection.anchor, Some(ids[1].clone()));
    }

    #[test]
    fn range_selection_uses_stable_visible_ids_and_survives_cancelled_actions() {
        let ids = ["a", "b", "c", "d"].map(|id| SessionId(id.into()));
        let mut selection = Selection::default();
        selection.click(ids[1].clone(), &ids, false, false);
        selection.click(ids[3].clone(), &ids, false, true);
        assert_eq!(selection.ids.len(), 3);
        selection.click(ids[2].clone(), &ids, true, false);
        assert_eq!(selection.ids.len(), 2);
        assert!(selection.ids.contains(&ids[1]));
        selection.click(ids[0].clone(), &ids[..1], false, true);
        assert_eq!(selection.ids, HashSet::from([ids[0].clone()]));
    }

    #[test]
    fn timeline_headings_tag_resolved_language_without_tagging_user_folders() {
        use chrono::Timelike;
        use gpui::{Entity, Role};

        struct Host {
            library: Entity<LibraryView>,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                crate::i18n::locale_scope(
                    "app-locale-root",
                    crate::i18n::SOURCE_LOCALE,
                    div().size_full().child(self.library.clone()),
                )
            }
        }

        let now = Utc::now();
        let tz = if (2..22).contains(&now.hour()) {
            chrono_tz::UTC
        } else {
            chrono_tz::Pacific::Honolulu
        };
        let session = |id: &str, title: &str, at: chrono::DateTime<Utc>, folder: &str| {
            let at: Arc<str> = at.to_rfc3339().into();
            desktop_runtime::SessionSummary {
                id: SessionId(id.into()),
                title: title.into(),
                updated_at: at.clone(),
                created_at: at,
                folder_path: folder.into(),
                tag_line: "".into(),
                event_start: "".into(),
                event_end: "".into(),
                event_all_day: false,
                event_color: "".into(),
                has_event: false,
                has_content: false,
                meeting_kind: None,
            }
        };
        let page = Arc::new(LibraryPage {
            items: Arc::from([
                session("today", "Morning notes", now, "Clients"),
                session(
                    "last-week",
                    "Last week",
                    now - chrono::Duration::days(7),
                    "",
                ),
            ]),
            offset: 0,
            has_more: false,
        });
        let tomorrow = now + chrono::Duration::days(1);
        let events = EventWindow {
            events: Arc::from([super::timeline::TimelineEvent {
                id: "ev-tomorrow".into(),
                title: "Standup".into(),
                start: tomorrow,
                end: Some(tomorrow + chrono::Duration::minutes(30)),
                all_day: false,
                tracking: "".into(),
                series: "".into(),
                color: "".into(),
                meeting: true,
            }]),
            ..EventWindow::default()
        };

        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(280.), px(480.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("es")),
            move |_, cx| {
                let library = cx.new(LibraryView::new);
                library.update(cx, |library, cx| {
                    library.set_clock(false, Some(tz), cx);
                    library.set_events(events, cx);
                    library.set_page(page, cx);
                });
                Host { library }
            },
        );

        let tree = window.draw_tree();
        assert_eq!(
            tree.find(Role::Heading, "Hoy").effective_language(),
            Some("es")
        );
        assert_eq!(
            tree.find(Role::Heading, "Próximos").effective_language(),
            Some("es")
        );
        assert_eq!(
            tree.find(Role::Heading, "hace una semana")
                .effective_language(),
            Some("es")
        );

        window.set_locale("ko");
        let ko_tree = window.draw_tree();
        assert_eq!(
            ko_tree.find(Role::Heading, "오늘").effective_language(),
            Some("ko")
        );
        assert_eq!(
            ko_tree.find(Role::Heading, "예정").effective_language(),
            Some("ko")
        );
    }

    pub(super) fn note(id: &str, at: chrono::DateTime<Utc>) -> desktop_runtime::SessionSummary {
        let at: Arc<str> = at.to_rfc3339().into();
        desktop_runtime::SessionSummary {
            id: SessionId(id.into()),
            title: id.into(),
            updated_at: at.clone(),
            created_at: at,
            folder_path: "".into(),
            tag_line: "".into(),
            event_start: "".into(),
            event_end: "".into(),
            event_all_day: false,
            event_color: "".into(),
            has_event: false,
            has_content: true,
            meeting_kind: None,
        }
    }

    fn standup(start: chrono::DateTime<Utc>, connected: bool) -> EventWindow {
        EventWindow {
            events: Arc::from([super::timeline::TimelineEvent {
                id: "ev".into(),
                title: "Standup".into(),
                start,
                end: Some(start + chrono::Duration::minutes(30)),
                all_day: false,
                tracking: "".into(),
                series: "".into(),
                color: "".into(),
                meeting: true,
            }]),
            connected,
            ..EventWindow::default()
        }
    }

    #[test]
    fn a_row_names_its_meeting_kind_unless_the_note_is_locked() {
        let mut item = note("Weekly", Utc::now() - chrono::Duration::hours(1));
        item.meeting_kind = Some(MeetingKind::Interview);
        let id = item.id.clone();
        let page = Arc::new(LibraryPage {
            items: Arc::from([item]),
            offset: 0,
            has_more: false,
        });
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(280.), px(480.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            move |_, cx| {
                let mut library = LibraryView::new(cx);
                library.set_page(page, cx);
                library
            },
        );
        let label = || {
            window
                .draw_tree()
                .all()
                .iter()
                .map(|node| node.label().to_owned())
                .find(|label| label.starts_with("Weekly, "))
                .unwrap()
        };
        assert!(label().contains(", Interview, "));

        window
            .app
            .update(|cx| crate::application::lock::note_lock_changed(id, true, cx));
        let label = label();
        assert!(label.contains("Locked note"));
        assert!(!label.contains("Interview"));
    }

    #[gpui::test]
    fn home_shows_its_shortcuts_only_without_past_notes_or_an_upcoming_section(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let page = |items: Vec<desktop_runtime::SessionSummary>| {
            Arc::new(LibraryPage {
                items: items.into(),
                offset: 0,
                has_more: false,
            })
        };
        let now = Utc::now();
        let library = cx.new(LibraryView::new);
        library.update(cx, |library, cx| {
            library.set_events(standup(now + chrono::Duration::days(6), false), cx);
            library.set_page(
                page(vec![note("Later", now + chrono::Duration::days(6))]),
                cx,
            );
            assert!(
                library.is_empty(),
                "a meeting and a note past Upcoming's last day are left to Calendar"
            );
            library.set_events(standup(now + chrono::Duration::days(6), true), cx);
            assert!(
                !library.is_empty(),
                "a connected calendar keeps Upcoming, empty or not"
            );
            library.set_events(standup(now + chrono::Duration::days(2), false), cx);
            assert!(!library.is_empty());
            library.set_events(EventWindow::default(), cx);
            assert!(library.is_empty());
            library.set_page(
                page(vec![note("Earlier", now - chrono::Duration::hours(1))]),
                cx,
            );
            assert!(!library.is_empty());
        });
    }

    #[gpui::test]
    fn an_unreadable_event_title_does_not_empty_or_freeze_upcoming(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;
        use gpui::Entity;

        use crate::{
            test_support::wait_until,
            workspace::{WorkspaceView, calendar::open_event, shell::tests::shortcut_workspace},
        };

        let sql = |runtime: &desktop_runtime::RuntimeHandle, sql: &str| {
            block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
        };
        let shows = |workspace: &Entity<WorkspaceView>,
                     expected: &[&str],
                     cx: &mut gpui::VisualTestContext| {
            wait_until(cx.executor(), "the upcoming titles", || {
                workspace.read_with(cx, |workspace, cx| {
                    let library = workspace.library.read(cx);
                    let days = library.timeline.upcoming.iter().flatten();
                    days.flat_map(|day| &day.items)
                        .map(|&item| match library.timeline.items[item].source {
                            Source::Event(index) => &*library.events.events[index].title,
                            Source::Session(_) => "a note",
                        })
                        .eq(expected.iter().copied())
                })
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        sql(
            &runtime,
            "INSERT INTO events(id,title,meeting_link,started_at,ended_at)
             SELECT value,value,'https://meet.example/'||value,
                 strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+1)||' hours'),
                 strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+2)||' hours')
             FROM json_each('[\"Standup\",\"Planning\",\"Review\"]')",
        );
        shows(&workspace, &["Standup", "Planning", "Review"], window);
        sql(
            &runtime,
            "UPDATE events SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id='Planning'",
        );
        shows(
            &workspace,
            &["Standup", "Planning \u{fffd}", "Review"],
            window,
        );
        sql(
            &runtime,
            "UPDATE events SET title='Standup 회의' WHERE id='Standup'",
        );
        sql(&runtime, "DELETE FROM events WHERE id='Review'");
        shows(&workspace, &["Standup 회의", "Planning \u{fffd}"], window);
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        shows(&workspace, &["Standup 회의", "Planning \u{fffd}"], window);
        sql(
            &runtime,
            "UPDATE events SET title='Daily' WHERE id='Standup'",
        );
        shows(&workspace, &["Daily", "Planning \u{fffd}"], window);
        let opened = open_event(&runtime, "Planning".into(), None).unwrap();
        assert!(block_on(opened.receive()).is_err());
        let stored = sql(
            &runtime,
            "SELECT hex(title) AS title, (SELECT count(*) FROM sessions) AS notes
             FROM events WHERE id='Planning'",
        );
        assert_eq!(stored[0]["title"], "506C616E6E696E6720FF");
        assert_eq!(stored[0]["notes"], 0);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_unreadable_event_people_list_does_not_empty_or_freeze_upcoming(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;
        use gpui::Entity;

        use crate::{
            test_support::wait_until,
            workspace::{WorkspaceView, shell::tests::shortcut_workspace},
        };

        let sql = |runtime: &desktop_runtime::RuntimeHandle, sql: &str| {
            block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
        };
        let shows = |workspace: &Entity<WorkspaceView>,
                     expected: &[&str],
                     cx: &mut gpui::VisualTestContext| {
            wait_until(cx.executor(), "the upcoming meetings", || {
                workspace.read_with(cx, |workspace, cx| {
                    let library = workspace.library.read(cx);
                    let days = library.timeline.upcoming.iter().flatten();
                    days.flat_map(|day| &day.items)
                        .map(|&item| match library.timeline.items[item].source {
                            Source::Event(index) => &*library.events.events[index].title,
                            Source::Session(_) => "a note",
                        })
                        .eq(expected.iter().copied())
                })
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        sql(
            &runtime,
            r#"INSERT INTO events(id,title,participants_json,started_at,ended_at)
               SELECT value,value,iif(value='Errand','[]','[{"email":"sam@example.test"}]'),
                   strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+1)||' minutes'),
                   strftime('%Y-%m-%dT%H:%M:%SZ','now','+'||(key+60)||' minutes')
               FROM json_each('["Standup","Planning","Errand","Review"]')"#,
        );
        shows(&workspace, &["Standup", "Planning", "Review"], window);
        sql(
            &runtime,
            "UPDATE events SET participants_json=CAST(x'5bff5d' AS TEXT) WHERE id='Planning'",
        );
        sql(&runtime, "DELETE FROM events WHERE id='Review'");
        for rename in 0..10 {
            let title = format!("Daily {rename}");
            sql(
                &runtime,
                &format!("UPDATE events SET title='{title}' WHERE id='Standup'"),
            );
            shows(&workspace, &[&title, "Planning"], window);
        }
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        shows(&workspace, &["Daily 9", "Planning"], window);
        let stored = sql(
            &runtime,
            "SELECT hex(participants_json) AS people FROM events WHERE id='Planning'",
        );
        assert_eq!(stored[0]["people"], "5BFF5D");
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn upcoming_ends_current_after_a_busy_queue(cx: &mut gpui::TestAppContext) {
        use futures::executor::block_on;

        use crate::{
            test_support::{block_queue, run_queued, wait_until},
            workspace::{calendar::ITEM_CHANGES, shell::tests::shortcut_workspace},
        };

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let write = |sql: &str| {
            let sql = sql.to_owned();
            let reply = runtime.service(move |services| async move {
                services
                    .executor
                    .execute(sql, vec![])
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            });
            block_on(reply.unwrap().receive()).unwrap();
        };
        let shows = |expected: &str, cx: &mut gpui::VisualTestContext| {
            wait_until(cx.executor(), expected, || {
                workspace.read_with(cx, |workspace, cx| {
                    let events = &workspace.library.read(cx).events.events;
                    events
                        .first()
                        .is_some_and(|event| &*event.title == expected)
                })
            })
        };
        write(
            "INSERT INTO events(id,title,started_at,ended_at) VALUES('one','First',
             strftime('%Y-%m-%dT%H:%M:%SZ','now','+1 hour'),
             strftime('%Y-%m-%dT%H:%M:%SZ','now','+2 hours'))",
        );
        shows("First", window);
        let changes = runtime.watch_changes(ITEM_CHANGES.into(), vec![]);
        let mut changes = block_on(changes.unwrap().receive()).unwrap();
        run_queued(window.executor(), &runtime);

        let release = block_queue(&runtime, "SELECT 1".into(), false);
        changes.snapshots.borrow_and_update();
        write("UPDATE events SET title='Second' WHERE id='one'");
        for count in 0..=desktop_runtime::QUEUE_CAPACITY {
            wait_until(window.executor(), "the change", || {
                changes.snapshots.has_changed().unwrap()
            });
            changes.snapshots.borrow_and_update();
            write(&format!(
                "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES('unrelated','{count}')"
            ));
        }
        window.run_until_parked();
        assert!(runtime.flush().is_ok(), "refreshes filled the queue");
        release();
        shows("Second", window);
        run_queued(window.executor(), &runtime);

        let release = block_queue(&runtime, "SELECT 1".into(), true);
        let refused = runtime.metrics().busy;
        write("UPDATE events SET title='Third' WHERE id='one'");
        wait_until(window.executor(), "the refused refresh", || {
            runtime.metrics().busy > refused
        });
        release();
        shows("Third", window);
        block_on(changes.unsubscribe()).unwrap();
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn keyboard_walks_upcoming_notes_before_past_notes(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let now = Utc::now();
        let mut prep = note("Prep", now - chrono::Duration::days(3));
        prep.event_start = (now + chrono::Duration::hours(2)).to_rfc3339().into();
        let page = Arc::new(LibraryPage {
            items: Arc::from([note("Earlier", now - chrono::Duration::hours(1)), prep]),
            offset: 0,
            has_more: false,
        });
        let (library, cx) = cx.add_window_view(|_, cx| {
            let mut library = LibraryView::new(cx);
            library.set_events(standup(now + chrono::Duration::hours(1), true), cx);
            library.set_page(page, cx);
            library
        });
        let opened = Arc::new(std::sync::Mutex::new(Vec::<SessionId>::new()));
        let recorded = opened.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&library, move |_, event, _| {
                if let OpenNote::Current(id) = event {
                    recorded.lock().unwrap().push(id.clone());
                }
            })
        });
        cx.update(|window, cx| {
            let focus = library.read(cx).focus.clone();
            focus.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("down");
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            [SessionId("Prep".into()), SessionId("Earlier".into())]
        );
    }

    #[gpui::test]
    fn select_all_and_bulk_delete_skip_hidden_empty_past_notes(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let newer: Arc<str> = (Utc::now() - chrono::Duration::days(1)).to_rfc3339().into();
        let past_start: Arc<str> = (Utc::now() - chrono::Duration::days(2)).to_rfc3339().into();
        let past_end: Arc<str> = (Utc::now() - chrono::Duration::days(2)
            + chrono::Duration::minutes(30))
        .to_rfc3339()
        .into();
        let page = Arc::new(LibraryPage {
            items: Arc::from([
                desktop_runtime::SessionSummary {
                    id: SessionId("visible-1".into()),
                    title: "Project notes".into(),
                    created_at: newer.clone(),
                    updated_at: newer,
                    folder_path: "".into(),
                    tag_line: "".into(),
                    event_start: "".into(),
                    event_end: "".into(),
                    event_all_day: false,
                    event_color: "".into(),
                    has_event: false,
                    has_content: true,
                    meeting_kind: None,
                },
                desktop_runtime::SessionSummary {
                    id: SessionId("hidden-empty-event".into()),
                    title: "Skipped standup".into(),
                    created_at: past_start.clone(),
                    updated_at: past_start.clone(),
                    folder_path: "".into(),
                    tag_line: "".into(),
                    event_start: past_start.clone(),
                    event_end: past_end,
                    event_all_day: false,
                    event_color: "".into(),
                    has_event: true,
                    has_content: false,
                    meeting_kind: None,
                },
                desktop_runtime::SessionSummary {
                    id: SessionId("visible-2".into()),
                    title: "Design review".into(),
                    created_at: past_start.clone(),
                    updated_at: past_start,
                    folder_path: "".into(),
                    tag_line: "".into(),
                    event_start: "".into(),
                    event_end: "".into(),
                    event_all_day: false,
                    event_color: "".into(),
                    has_event: false,
                    has_content: true,
                    meeting_kind: None,
                },
            ]),
            offset: 0,
            has_more: false,
        });
        let (library, cx) = cx.add_window_view(|_, cx| {
            let mut library = LibraryView::new(cx);
            library.set_page(page, cx);
            library
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<Arc<[SessionId]>>::new()));
        let recorded = deleted.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&library, move |_, event, _| {
                if let OpenNote::DeleteSelected(ids) = event {
                    recorded.lock().unwrap().push(ids.clone());
                }
            })
        });
        cx.update(|window, cx| {
            let focus = library.read(cx).focus.clone();
            focus.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_keystrokes("backspace");
        let batches = deleted.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0].as_ref(),
            &[SessionId("visible-1".into()), SessionId("visible-2".into())]
        );
    }
}
