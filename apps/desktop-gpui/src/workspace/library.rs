use std::{collections::HashSet, sync::Arc};

use crate::ui::a11y::Accessible;
use crate::ui::components::{Button, ButtonVariant};
use chrono::{Datelike, Utc};
use chrono_tz::Tz;
use desktop_runtime::{LibraryPage, SessionId};
use gpui::{
    AnimationExt, Context, EventEmitter, FocusHandle, Hsla, ListAlignment, ListOffset, ListState,
    Pixels, Render, Window, div, linear_color_stop, linear_gradient, list, prelude::*, px, svg,
};

use super::resource_list::{MenuItem, native_context_menu};
pub(super) use super::timeline::folder_label;
use super::timeline::{self, EventWindow, Row, Source, Timeline, local_time};
use crate::meeting::{
    live::{LiveState, SessionMode},
    widgets::{dancing_sticks, spinner as spinner_icon},
};
use crate::ui::theme::{Theme, monospace_font, radius, theme};

/// How far one pull with the fingers down has to go on past Home's top before Open calendar
/// pops out: twice the 60 DIP Chromium waits for before a touchpad overscroll starts.
const CALENDAR_PULL: f32 = 120.;
/// Open calendar pops out about 16% past its row at 150 ms, then settles by about 350 ms.
const CALENDAR_POP: gpui::SpringConfig = gpui::SpringConfig::new(576., 24., 1.);
const CALENDAR_ROW_HEIGHT: f32 = 40.;
const LABEL_TOP: f32 = 4.;
const LABEL_HEIGHT: f32 = 16.;
/// The space above a section label that follows other rows.
const SECTION_GAP: f32 = 24.;
const FADE_HEIGHT: f32 = 28.;
const SCROLL_TOP_DURATION: std::time::Duration = std::time::Duration::from_millis(250);
const NOTE_ROW_HEIGHT: f32 = 54.;
/// More new rows than this replace the list with height estimates instead of splicing them in.
const BULK_ROWS: usize = 64;

pub struct LibraryView {
    page: Arc<LibraryPage>,
    events: EventWindow,
    timeline: Timeline,
    keys: Vec<RowKey>,
    selection: Selection,
    active: Option<SessionId>,
    recording: HashSet<SessionId>,
    /// The calendar event whose note is being created or found.
    opening: Option<Arc<str>>,
    scroll: ListState,
    focus: FocusHandle,
    /// Open calendar shows above Home after a scroll on past its top, until a scroll down.
    shows_calendar: bool,
    title_row: Option<Pixels>,
    /// How far scrolls have gone on past the top, and where the list's top was last seen.
    pulled: Pixels,
    scroll_top: Pixels,
    /// Whether fingers are on the trackpad, once the platform has reported a gesture phase.
    touching: Option<bool>,
    /// Scroll to top's own focus, so the keyboard reaches it from the timeline.
    top_focus: FocusHandle,
    /// Scroll to top's animation: when it started and how far it had to go.
    scrolling_to_top: Option<(std::time::Instant, Pixels)>,
    menu: Option<NoteMenu>,
    menu_index: usize,
    use_24_hour_time: bool,
    timezone: Option<Tz>,
    show_folder: bool,
    show_tags: bool,
    /// A row `scroll_row_to` anchored at the top, centred once its neighbours are measured.
    centring: Option<(usize, f32, bool)>,
    /// The open note's row has not loaded yet; reveal it when it does, like shipping's
    /// selected-row ref.
    reveal_active: bool,
    _locale_subscription: gpui::Subscription,
}

#[derive(Clone)]
struct NoteMenu {
    position: gpui::Point<gpui::Pixels>,
    ids: Arc<[SessionId]>,
    bulk: bool,
    /// An event row's tracking id and series, for its delete menu.
    event: Option<(Arc<str>, Arc<str>)>,
    /// The note's Lock / Unlock Note label, when device authentication is available.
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
    /// Deletes at once with an Undo toast.
    Delete(Arc<[SessionId]>),
    /// A multi-selection's delete, which asks first.
    DeleteSelected(Arc<[SessionId]>),
    /// Files notes into `folder` ("" takes them out); `create` makes the folder first.
    Move {
        ids: Arc<[SessionId]>,
        folder: Arc<str>,
        create: bool,
    },
    /// A calendar event without a note yet; the workspace creates or finds its note.
    Event(Arc<str>),
    /// Hide a calendar event or its recurring series.
    Ignore(anlg_db_app::IgnoredCalendarItemKind, Arc<str>),
    Calendar,
    /// The live item's stop control, for that item's note.
    StopListening(SessionId),
}
impl EventEmitter<OpenNote> for LibraryView {}

#[derive(Default)]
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

/// Stable row identity, so a new note or a passing minute does not reset the scroll.
#[derive(Clone, PartialEq)]
enum RowKey {
    Heading(Arc<str>),
    Session(SessionId),
    Event(Arc<str>),
    Section(Arc<str>),
    /// The Upcoming card, by its days and items, so a changed card is measured again.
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
        let scroll = ListState::new(0, ListAlignment::Top, px(256.));
        let entity = cx.entity().downgrade();
        // The sticky heading, the fades and Scroll to top depend on the scroll position. Scrolling
        // by hand stops a scroll to the top.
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
            active: None,
            recording: HashSet::new(),
            opening: None,
            scroll,
            focus: cx.focus_handle(),
            shows_calendar: false,
            title_row: None,
            pulled: px(0.),
            scroll_top: px(0.),
            touching: None,
            top_focus: cx.focus_handle().tab_stop(true),
            scrolling_to_top: None,
            menu: None,
            menu_index: 0,
            use_24_hour_time: false,
            timezone: None,
            show_folder: true,
            show_tags: false,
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

    pub fn set_title_row(&mut self, title_row: Option<Pixels>, cx: &mut Context<Self>) {
        if self.title_row != title_row {
            self.title_row = title_row;
            self.scroll.remeasure_items(0..self.keys.len().min(1));
            cx.notify();
        }
    }

    pub fn set_page(&mut self, page: Arc<LibraryPage>, cx: &mut Context<Self>) {
        self.selection
            .ids
            .retain(|id| page.items.iter().any(|item| &item.id == id));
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

    /// The viewer's local date.
    pub fn today(&self) -> chrono::NaiveDate {
        local_time(Utc::now(), self.timezone).date_naive()
    }

    /// Re-derives time-dependent rows and returns when to call again.
    pub fn tick(&mut self, cx: &mut Context<Self>) -> std::time::Duration {
        self.rebuild(false, cx);
        self.timeline.next_refresh()
    }

    /// Whether Home has no Upcoming section and no past notes, so it shows its shortcuts.
    pub fn is_empty(&self) -> bool {
        self.timeline.rows.is_empty()
    }

    /// The meeting the collapsed sidebar badge points at, unless it is the open note.
    pub fn has_upcoming_meeting(&self) -> bool {
        self.timeline
            .meeting
            .is_some_and(|item| match self.timeline.items[item].source {
                Source::Session(index) => self.active.as_ref() != Some(&self.page.items[index].id),
                Source::Event(_) => true,
            })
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
            |id| active == Some(id) || recording.contains(id),
        );
        let keys = row_keys(&timeline, &self.page, &events);
        let old = &self.keys;
        let prefix = old.iter().zip(&keys).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(keys[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let (replaced, inserted) = (prefix..old.len() - suffix, keys.len() - prefix - suffix);
        if self.timeline.rows.is_empty() || inserted > BULK_ROWS {
            // GPUI counts a row it hasn't drawn as zero height and stops each scroll at the
            // drawn rows, so one multi-notch wheel event moved about a screen. Rows that arrive
            // in bulk get an estimated height instead, and the top row stays where it was.
            let top = self.scroll.logical_scroll_top();
            self.scroll
                .reset_with_uniform_height(keys.len(), px(NOTE_ROW_HEIGHT));
            if !old.is_empty() {
                self.scroll.scroll_to(if top.item_ix < replaced.start {
                    top
                } else if top.item_ix >= replaced.end {
                    ListOffset {
                        item_ix: top.item_ix - replaced.len() + inserted,
                        ..top
                    }
                } else {
                    ListOffset {
                        item_ix: replaced.start,
                        offset_in_item: px(0.),
                    }
                });
            }
        } else {
            // Splice only the rows that changed, so refreshes keep the scroll position.
            if !replaced.is_empty() || inserted > 0 {
                self.scroll.splice(replaced, inserted);
            }
            if remeasure {
                self.scroll.remeasure_items(0..keys.len());
            }
        }
        self.keys = keys;
        self.timeline = timeline;
        if self.reveal_active {
            self.reveal_active_row();
        }
        cx.notify();
    }

    pub fn set_active(&mut self, active: Option<SessionId>, cx: &mut Context<Self>) {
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

    /// Shipping's `scrollTimelineItemIntoView`: only a row outside, or within 12px of an edge
    /// of, the viewport moves, and it lands centred a little above the middle.
    fn reveal_row(&mut self, row: usize) {
        let viewport = self.scroll.viewport_bounds();
        let margin = px(12.);
        let visible = self.scroll.bounds_for_item(row).is_some_and(|item| {
            item.top() >= viewport.top() + margin && item.bottom() <= viewport.bottom() - margin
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

    /// Session ids in Home's order, for keyboard and range selection.
    fn visible_sessions(&self) -> Vec<SessionId> {
        self.timeline
            .order()
            .filter_map(|item| match self.timeline.items[item].source {
                Source::Session(index) => Some(self.page.items[index].id.clone()),
                Source::Event(_) => None,
            })
            .collect()
    }

    /// Scrolls a row so its middle sits at `ratio` of the viewport height.
    /// Puts `row`'s centre at `ratio` of the viewport height. Rows the list has not laid out
    /// yet have no height, so the row is anchored first and centred on the next frame, after
    /// the anchored layout measured it and the rows above it.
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
            // Measured from where the row landed: near the end the list clamps the anchor, so
            // the row is not necessarily at the top.
            Some((row, ratio, true)) => {
                if let Some(bounds) = self.scroll.bounds_for_item(row) {
                    let viewport = self.scroll.viewport_bounds();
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

    /// How far the timeline can still scroll down.
    fn remaining_scroll(&self) -> Pixels {
        let offset = -self.scroll.scroll_px_offset_for_scrollbar().y;
        self.scroll.max_offset_for_scrollbar().y - offset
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
            Some(Row::Section { label, locale }) => self
                .label_row(label.clone(), row, colors)
                .id(("timeline-section", row))
                .a11y_heading(gpui::SharedString::from(label), 2)
                .a11y_language(locale)
                .block_mouse_except_scroll()
                .into_any_element(),
            Some(Row::Upcoming) => {
                self.upcoming_card(colors, crate::ui::theme::is_dark(window), cx)
            }
            Some(Row::Heading { label, locale }) => self
                .label_row(label.clone(), row, colors)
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

    /// The Upcoming card: one row per day, the date beside that day's meetings and notes.
    fn upcoming_card(
        &mut self,
        colors: Theme,
        dark: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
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
            // A step lighter than Home's `card` canvas. In light mode that canvas is already
            // white, so the card stays white and its hairline sets it apart.
            .bg(if dark { colors.muted } else { colors.card });
        if days.is_empty() {
            let none = crate::i18n::t_resolved("No upcoming events", cx);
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
        card.children(days.into_iter().enumerate().map(|(index, day)| {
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
                        .gap_2()
                        // With the card's border and the row's padding, the day starts where
                        // the section labels do.
                        .pl(px(3.))
                        .child(
                            // Today's circle fits two digits; every day takes its width, so the
                            // weekdays line up.
                            div()
                                .size(px(36.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .text_2xl()
                                .line_height(px(28.))
                                .font_weight(crate::ui::theme::MEDIUM)
                                .map(|number| {
                                    if date == today {
                                        number
                                            .justify_center()
                                            .rounded(radius::FULL)
                                            .bg(colors.today)
                                            .text_color(colors.today_foreground)
                                    } else {
                                        number.text_color(colors.foreground)
                                    }
                                })
                                .child(date.day().to_string()),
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
                    div().flex_1().min_w_0().flex().flex_col().children(
                        day.items
                            .iter()
                            .map(|&item| self.upcoming_entry(item, colors, cx)),
                    ),
                )
        }))
        .into_any_element()
    }

    /// A meeting or note in the Upcoming card, opened like a timeline row.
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
                    None,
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
                let stop_listening = crate::i18n::t_resolved("Stop listening", cx);
                view.child(
                    div()
                        .id("upcoming-live-stop")
                        .a11y_button(stop_listening.text)
                        .a11y_language(stop_listening.locale)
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
                                    colors.destructive,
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
                                        .text_color(colors.destructive),
                                ),
                        ),
                )
            });
        self.interactive(content, entry.source, title, cx)
            .group("upcoming-live-item")
            .into_any_element()
    }

    /// A timeline item's mouse handling: open on click, the note or event menu on right-click,
    /// and dragging a note into chat or another note.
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
        // Shipping's timeline items drag into chat (as context) and into notes (as a mention).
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
        // Shipping turns only an actively listening note red; finalizing shows a spinner.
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
        // Shipping's row puts the lock before the spinner, inside the item's padding.
        let lock_glyph = session
            .as_ref()
            .and_then(|id| super::note_lock::glyph(id, colors.muted_foreground, cx));
        let lock_right = if live { 40. } else { 12. } + if spinner { 22. } else { 0. };
        let extra_rows = usize::from(!folder.is_empty()) + usize::from(!tags.is_empty());
        // Shipping's row is a `<button>` named by its visible text.
        let untitled = crate::i18n::t("Untitled", cx);
        let locked_note = crate::i18n::t("Locked note", cx);
        let label = [
            folder.as_str(),
            if title.is_empty() { untitled } else { &title },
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
        // Shipping's stylesheet never generates the item's `bg-destructive/8`, `bg-destructive/20`
        // and `text-destructive-foreground/65` classes, so upcoming items have no tint or gauge
        // track and live metadata stays full white. Match what ships.
        let secondary = if live {
            colors.destructive_foreground
        } else {
            colors.muted_foreground
        };
        let content = self
            .interactive(div().id(id), entry.source, title.clone(), cx)
            .a11y_row(label, selected)
            .when(cursor, |view| view.aria_active_descendant())
            .w_full()
            .min_w_0()
            .h(px(NOTE_ROW_HEIGHT + 18. * extra_rows as f32))
            .flex()
            .flex_col()
            .gap(px(2.))
            .px_3()
            .py_2()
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
            .when(!folder.is_empty(), |view| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .flex_shrink_0()
                        .h(px(16.))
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
                        .child(div().min_w_0().truncate().child(folder)),
                )
            })
            .child(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .truncate()
                    .child(if title.is_empty() {
                        crate::i18n::t_shared("Untitled", cx)
                    } else {
                        gpui::SharedString::from(title)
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
                        .line_clamp(1)
                        .text_ellipsis()
                        .child(gpui::SharedString::from(tags)),
                )
            });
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
                let stop_listening = crate::i18n::t_resolved("Stop listening", cx);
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
                                .a11y_button(stop_listening.text)
                                .a11y_language(stop_listening.locale)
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

    fn label_top(&self, row: usize) -> f32 {
        match (row, self.title_row) {
            (0, Some(title_row)) => (f32::from(title_row) - LABEL_HEIGHT) / 2.,
            (0, None) => LABEL_TOP,
            _ => SECTION_GAP,
        }
    }

    fn heading_height(&self) -> Pixels {
        px(self.label_top(0) + LABEL_HEIGHT + 8.)
    }

    fn label_row(&self, label: Arc<str>, row: usize, colors: Theme) -> gpui::Div {
        section_label(label, self.label_top(row), colors)
            .when_some(self.title_row.filter(|_| row == 0), |label, title_row| {
                label.min_h(title_row)
            })
    }

    /// Shipping's `sticky` bucket heading: one pins at a time, and the next bucket pushes it up
    /// and out of the timeline, which clips it like the scroll container clips CSS sticky. Rows
    /// scrolling up under it fade out instead of being cut.
    fn sticky_heading(&self, colors: Theme) -> Option<gpui::Div> {
        let top = self.scroll.logical_scroll_top();
        if top.item_ix == 0 && top.offset_in_item <= px(0.) {
            return None;
        }
        let (index, label, end) = self.timeline.sticky(top.item_ix)?;
        // While its own row is the top one, the label covers that row's label until the gap above
        // it scrolls away, and the fade under it comes in as it does.
        let gap = px(self.label_top(index) - self.label_top(0));
        let (below, fade_in) = if index == top.item_ix && gap > px(0.) {
            let below = (gap - top.offset_in_item).max(px(0.));
            (below, 1. - below / gap)
        } else {
            (px(0.), 1.)
        };
        let viewport = self.scroll.viewport_bounds();
        let shift = end
            .and_then(|end| self.scroll.bounds_for_item(end))
            .map_or(px(0.), |bounds| {
                (bounds.top() - viewport.top() - self.heading_height()).min(px(0.))
            });
        Some(
            div().absolute().inset_0().overflow_hidden().child(
                div()
                    .absolute()
                    .top(below + shift)
                    .left_0()
                    .right_0()
                    .child(
                        section_label(label.clone(), self.label_top(0), colors)
                            .bg(colors.card)
                            // A click on the pinned heading must not open the note scrolled
                            // under it; the notes showing through the fade stay clickable.
                            .block_mouse_except_scroll(),
                    )
                    .child(fade(colors.card, true).opacity(fade_in)),
            ),
        )
    }

    /// One firm pull on up past Home's top shows Open calendar, and scrolling down hides it again.
    fn pull_past_top(&mut self, event: &gpui::ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        match event.touch_phase {
            gpui::TouchPhase::Started => {
                self.touching = Some(true);
                self.pulled = px(0.);
            }
            gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled => self.touching = Some(false),
            gpui::TouchPhase::Moved => {}
        }
        // macOS delivers a flick's coast after the fingers lift as more Moved events, so only
        // distance pulled with the fingers down counts. Wheel notches never coast.
        let coasting =
            self.touching == Some(false) && matches!(event.delta, gpui::ScrollDelta::Pixels(_));
        let delta = event.delta.pixel_delta(px(20.)).y;
        let top = -self.scroll.scroll_px_offset_for_scrollbar().y;
        let before = std::mem::replace(&mut self.scroll_top, top);
        let shows = if delta < px(0.) || top > px(0.) {
            self.pulled = px(0.);
            false
        } else {
            if !coasting {
                self.pulled += (delta - before).max(px(0.));
            }
            self.shows_calendar || self.pulled >= px(CALENDAR_PULL)
        };
        if shows != self.shows_calendar {
            self.shows_calendar = shows;
            cx.notify();
        }
    }

    /// Open calendar, springing out above the timeline as if Home were pulled down.
    fn open_calendar_button(&self, colors: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let label = crate::i18n::t_resolved("Open calendar", cx);
        let row = div()
            .id("open-calendar-row")
            .flex_shrink_0()
            .overflow_hidden()
            .flex()
            .justify_center()
            .items_end()
            .pb_1()
            .child(
                Button::new("open-calendar", ButtonVariant::Outline, &colors)
                    .label(label.text)
                    .a11y_language(label.locale)
                    .block_mouse_except_scroll()
                    .child(
                        svg()
                            .path("workspace/Calendar03Icon.svg")
                            .size(px(14.))
                            .text_color(colors.muted_foreground),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shows_calendar = false;
                        cx.emit(OpenNote::Calendar);
                    })),
            );
        if cx.reduce_motion() {
            return row.h(px(CALENDAR_ROW_HEIGHT)).into_any_element();
        }
        row.with_spring(
            "open-calendar-pop",
            gpui::SpringAnimation::new(CALENDAR_POP)
                .to(1.)
                .from(0.)
                .with_epsilon(0.01),
            |row, pop| row.h(px(CALENDAR_ROW_HEIGHT * pop)),
        )
        .into_any_element()
    }

    /// Scroll to top shows once Home has scrolled more than a screen.
    fn shows_scroll_top(&self) -> bool {
        let screen = self.scroll.viewport_bounds().size.height;
        screen > px(0.) && -self.scroll.scroll_px_offset_for_scrollbar().y > screen
    }

    /// Back to the top of Home: an eased scroll, or a jump when motion is reduced. The keyboard
    /// lands back in the timeline.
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

    /// Moves a scroll to the top along by the time since it started, easing out.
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

    fn scroll_top_button(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = crate::i18n::t_resolved("Scroll to top", cx);
        Button::new("timeline-scroll-top", ButtonVariant::Outline, &colors)
            .label(label.text)
            .a11y_language(label.locale)
            .track_focus(&self.top_focus)
            .when(self.top_focus.is_focused(window), |button| {
                button.border_color(colors.ring)
            })
            .block_mouse_except_scroll()
            .child(
                svg()
                    .path("workspace/ArrowUp02Icon.svg")
                    .size(px(14.))
                    .text_color(colors.muted_foreground),
            )
            .on_click(cx.listener(|this, _, window, cx| this.scroll_to_top(window, cx)))
            .into_any_element()
    }

    fn title_band(
        &self,
        title_row: Pixels,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let shown = (self.scroll_top / px(FADE_HEIGHT)).clamp(0., 1.);
        let names = (shown > 0.)
            .then(|| self.title_names(title_row, shown, colors))
            .flatten();
        let scroll_top = self
            .shows_scroll_top()
            .then(|| self.scroll_top_button(colors, window, cx));
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .child(
                div()
                    .h(title_row)
                    .px_2()
                    .flex()
                    .items_center()
                    .bg(colors.card.opacity(shown))
                    .block_mouse_except_scroll()
                    .child(crate::platform::windows::title_area().absolute().inset_0())
                    .child(div().flex_1())
                    .children(names)
                    .child(div().flex_1().flex().justify_end().children(scroll_top)),
            )
            .when(shown > 0., |band| {
                band.child(fade(colors.card, true).opacity(shown))
            })
    }

    fn title_names(&self, title_row: Pixels, shown: f32, colors: Theme) -> Option<gpui::Div> {
        let viewport = self.scroll.viewport_bounds();
        let line = |index: usize| {
            self.scroll
                .bounds_for_item(index)
                .map(|bounds| bounds.top() - viewport.top() + px(self.label_top(index)))
        };
        let top = self.scroll.logical_scroll_top();
        let (index, mut label) = self.timeline.label_for(top.item_ix)?;
        let mut next = self.timeline.label_after(index);
        while let Some((index, text)) =
            next.filter(|(index, _)| line(*index).is_some_and(|y| y < title_row))
        {
            label = text;
            next = self.timeline.label_after(index);
        }
        let leaving = next
            .and_then(|(index, _)| line(index))
            .map_or(1., |y| ((y - title_row) / px(FADE_HEIGHT)).clamp(0., 1.));
        let name = |label: &Arc<str>, opacity: f32| {
            div()
                .truncate()
                .text_center()
                .opacity(shown * opacity)
                .child(gpui::SharedString::from(label.clone()))
        };
        Some(
            div()
                .min_w_0()
                .px_2()
                .flex()
                .flex_col()
                .text_xs()
                .line_height(px(LABEL_HEIGHT))
                .font_weight(crate::ui::theme::MEDIUM)
                .text_color(colors.muted_foreground)
                .child(name(label, leaving))
                .children(
                    next.filter(|_| leaving < 1.)
                        .map(|(_, next)| name(next, 1. - leaving).mt(px(-LABEL_HEIGHT))),
                ),
        )
    }

    /// Tab moves between the timeline and Scroll to top while it shows.
    fn tab_to_scroll_top(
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
            || !self.shows_scroll_top()
        {
            return;
        }
        let next = if self.top_focus.is_focused(window) {
            self.focus.clone()
        } else if self.focus.is_focused(window) {
            self.top_focus.clone()
        } else {
            return;
        };
        next.focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }
}

/// Upcoming's label, and every bucket's in the same style: `top` is the space above it.
fn section_label(label: Arc<str>, top: f32, colors: Theme) -> gpui::Div {
    div()
        .pl_3()
        .pt(px(top))
        .pb_2()
        .text_xs()
        .line_height(px(LABEL_HEIGHT))
        .font_weight(crate::ui::theme::MEDIUM)
        .text_color(colors.muted_foreground)
        .child(gpui::SharedString::from(label))
}

/// An Upcoming day's name for screen readers, and the words beside its number: the weekday,
/// under the month only when that isn't today's, as for Jan 2 seen in December.
fn upcoming_date(date: chrono::NaiveDate, today: chrono::NaiveDate) -> (String, Vec<String>) {
    let name = date.format("%A, %B %-d").to_string();
    let name = if date == today {
        format!("Today, {name}")
    } else {
        name
    };
    let other_month = (date.year(), date.month()) != (today.year(), today.month());
    let caption = other_month
        .then(|| date.format("%b").to_string())
        .into_iter()
        .chain([date.format("%a").to_string()])
        .collect();
    (name, caption)
}

/// Rows fading into the canvas at an edge instead of being cut: downwards from the top edge or a
/// pinned label, or upwards to the bottom edge.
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
        let colors = theme(window);
        let remaining = self.remaining_scroll();
        let top = self.scroll.logical_scroll_top();
        let scrolled = top.item_ix > 0 || top.offset_in_item > px(0.);
        let sticky = self
            .title_row
            .is_none()
            .then(|| self.sticky_heading(colors))
            .flatten();
        // The keyboard and other scrolls move the list too: the next wheel starts from here, and
        // leaving the top hides Open calendar.
        self.scroll_top = -self.scroll.scroll_px_offset_for_scrollbar().y;
        if self.scroll_top > px(0.) {
            self.shows_calendar = false;
        }
        let open_calendar = self
            .shows_calendar
            .then(|| self.open_calendar_button(colors, cx));
        let shows_scroll_top = self.shows_scroll_top();
        // Hiding a focused Scroll to top hands the keyboard back to the timeline.
        if !shows_scroll_top && self.top_focus.is_focused(window) {
            self.focus.focus(window, cx);
        }
        let scroll_top = (shows_scroll_top && self.title_row.is_none()).then(|| {
            div()
                .absolute()
                .top(px(8.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(self.scroll_top_button(colors, window, cx))
        });
        let band = self
            .title_row
            .map(|title_row| self.title_band(title_row, colors, window, cx));
        let (under_calendar, band) = if self.shows_calendar {
            (band, None)
        } else {
            (None, band)
        };
        let in_title_row = self.title_row.is_some();
        let timeline = div()
            .id("timeline")
            .a11y_group(gpui::Role::List, "Timeline")
            .w_full()
            .flex_1()
            .min_h_0()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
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
                .size_full(),
            )
            .when(remaining > px(12.), |view| {
                view.child(
                    fade(colors.card, false)
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0(),
                )
            })
            .map(|view| match sticky {
                Some(top) => view.child(top),
                None => view.when(scrolled && !in_title_row, |view| {
                    view.child(
                        fade(colors.card, true)
                            .absolute()
                            .left_0()
                            .right_0()
                            .top_0(),
                    )
                }),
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
            .relative()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(Self::tab_to_scroll_top))
            .on_scroll(cx.listener(Self::pull_past_top))
            .children(under_calendar)
            .children(open_calendar)
            .child(timeline)
            .children(scroll_top)
            .children(band)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    has_event: false,
                    has_content: false,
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
        // The last rows cannot scroll to the top, so they are centred from where they land.
        library.update(cx, |library, cx| {
            library.set_active(Some(SessionId("note-58".into())), cx)
        });
        cx.run_until_parked();
        assert!(
            offset(cx).item_ix > top.item_ix,
            "a hidden row scrolls into view"
        );
        assert_shown("note-58", cx);
        // A note opened before its row loads, like one created from a calendar event, is
        // revealed once the row arrives.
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
                    has_event: false,
                    has_content: false,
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
        // Startup shows an empty page before the library query returns.
        set_page(0, cx);
        set_page(500, cx);
        // One Windows wheel event for 32 notches at three lines each.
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
        // 1,920 px passes roughly 23 rows of 54 px notes and 28 px headings.
        assert!(
            scrolled.item_ix >= 18,
            "the list stopped at row {}",
            scrolled.item_ix
        );
        // Older notes arriving in bulk below the viewport leave the visible rows in place.
        set_page(700, cx);
        assert_eq!(top(cx), scrolled);
    }

    /// Every Upcoming day repeated today's month beside its number, and nothing set today apart.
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
                has_event: false,
                has_content: false,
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
            }]),
            connected: false,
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
            tree.find(Role::Heading, "a week ago").effective_language(),
            Some("en")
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

    fn note(id: &str, at: chrono::DateTime<Utc>) -> desktop_runtime::SessionSummary {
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
            has_event: false,
            has_content: true,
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
            }]),
            connected,
        }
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
                    has_event: false,
                    has_content: true,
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
                    has_event: true,
                    has_content: false,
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
                    has_event: false,
                    has_content: true,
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
