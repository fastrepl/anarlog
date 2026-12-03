use std::{collections::HashSet, sync::Arc};

use crate::ui::a11y::Accessible;
use chrono::{Datelike, Utc};
use chrono_tz::Tz;
use desktop_runtime::{LibraryPage, SessionId};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla, ListAlignment, ListOffset,
    ListState, Pixels, Render, Subscription, Window, div, linear_color_stop, linear_gradient, list,
    prelude::*, px, rgb, svg,
};

pub(super) use super::timeline::folder_label;
use super::timeline::{
    self, EventWindow, Grouping, Row, Source, Timeline, View, local_time, timestamp,
};
use crate::meeting::{
    live::{LiveState, SessionMode},
    widgets::{dancing_sticks, spinner as spinner_icon},
};
use crate::ui::input::{InputEvent, TextInput};
use crate::ui::theme::{Theme, monospace_font, radius, theme};

const HEADING_HEIGHT: f32 = 28.;
/// Space above every date heading after the first, separating it from the previous day's notes.
const HEADING_GAP: f32 = 14.;
const NOTE_ROW_HEIGHT: f32 = 54.;
/// More new rows than this replace the list with height estimates instead of splicing them in.
const BULK_ROWS: usize = 64;
const RED_500: u32 = 0xfb2c36;

pub struct LibraryView {
    page: Arc<LibraryPage>,
    events: EventWindow,
    view: View,
    timeline: Timeline,
    keys: Vec<RowKey>,
    selection: Selection,
    active: Option<SessionId>,
    recording: HashSet<SessionId>,
    /// The calendar event whose note is being created or found.
    opening: Option<Arc<str>>,
    scroll: ListState,
    focus: FocusHandle,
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
    now_hovered: bool,
    /// The row whose title is being edited from the context menu's Rename.
    renaming: Option<Renaming>,
    _locale_subscription: gpui::Subscription,
}

struct Renaming {
    id: SessionId,
    input: Entity<TextInput>,
    _subscriptions: [Subscription; 2],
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
                crate::i18n::t("Rename", cx).to_owned(),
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
    /// The timeline's inline rename, with the new title.
    Rename(SessionId, Arc<str>),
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
    /// The live item's stop control.
    StopListening,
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
    Spacer,
    Heading(Arc<str>),
    Session(SessionId),
    Event(Arc<str>),
    Now(u32, u32),
}

fn row_keys(timeline: &Timeline, page: &LibraryPage, events: &EventWindow) -> Vec<RowKey> {
    timeline
        .rows
        .iter()
        .map(|row| match row {
            Row::TopSpacer => RowKey::Spacer,
            Row::Heading { label, .. } => RowKey::Heading(label.clone()),
            Row::Now { above, below } => RowKey::Now(*above as u32, *below as u32),
            Row::Item { item, .. } => match timeline.items[*item].source {
                Source::Session(index) => RowKey::Session(page.items[index].id.clone()),
                Source::Event(index) => RowKey::Event(events.events[index].id.clone()),
            },
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Visibility {
    Above,
    Visible,
    Below,
}

impl LibraryView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let scroll = ListState::new(0, ListAlignment::Top, px(256.));
        let entity = cx.entity().downgrade();
        // Chips, the sticky heading and the fade depend on the scroll position.
        scroll.set_scroll_handler(move |_, _, cx| {
            let _ = entity.update(cx, |this, cx| {
                this.now_hovered = false;
                cx.notify();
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
            view: View::default(),
            timeline: Timeline::default(),
            keys: Vec::new(),
            selection: Selection::default(),
            active: None,
            recording: HashSet::new(),
            opening: None,
            scroll,
            focus: cx.focus_handle(),
            menu: None,
            menu_index: 0,
            use_24_hour_time: false,
            timezone: None,
            show_folder: true,
            show_tags: false,
            centring: None,
            reveal_active: false,
            now_hovered: false,
            renaming: None,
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

    pub fn view(&self) -> View {
        self.view
    }

    pub fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.view != view {
            self.view = view;
            self.timeline = Timeline::default();
            self.rebuild(false, cx);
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

    /// Re-derives time-dependent rows and returns when to call again.
    pub fn tick(&mut self, cx: &mut Context<Self>) -> std::time::Duration {
        self.rebuild(false, cx);
        self.timeline.next_refresh()
    }

    /// The meeting the collapsed sidebar badge points at, unless it is the open note.
    pub fn has_upcoming_meeting(&self) -> bool {
        self.timeline.upcoming.as_ref().is_some_and(|upcoming| {
            match self.timeline.items[upcoming.item].source {
                Source::Session(index) => self.active.as_ref() != Some(&self.page.items[index].id),
                Source::Event(_) => true,
            }
        })
    }

    fn rebuild(&mut self, remeasure: bool, cx: &mut Context<Self>) {
        let events = self.events.clone();
        let active = self.active.as_ref();
        let recording = &self.recording;
        let timeline = timeline::build_for_locale(
            &self.page.items,
            &events,
            self.view,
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
            self.keys
                .iter()
                .position(|key| matches!(key, RowKey::Session(row) if row == id))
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

    fn menu_action(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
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
                (false, 0) => self.start_rename(menu.ids[0].clone(), window, cx),
                (false, 1) => cx.emit(OpenNote::Window(menu.ids[0].clone())),
                (false, 2) => cx.emit(OpenNote::Reveal(menu.ids[0].clone())),
                (false, 3) if menu.lock.is_some() => {
                    super::note_lock::toggle_from_menu(menu.ids[0].clone(), cx)
                }
                (false, 3 | 4) => cx.emit(OpenNote::Delete(menu.ids)),
                (true, 0) => cx.emit(OpenNote::DeleteSelected(menu.ids)),
                _ => {}
            }
        }
        cx.notify();
    }

    /// Swaps the row's title for a field holding it; Enter or leaving the field saves, Escape
    /// cancels.
    fn start_rename(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self
            .page
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.to_string())
        else {
            return;
        };
        let input = cx.new(|cx| {
            let mut input = TextInput::new(crate::i18n::t("Untitled", cx), cx)
                .inline()
                .label(crate::i18n::t("Note title", cx));
            input.set_text(title, cx);
            input.select_all(cx);
            input
        });
        let submit = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::Submitted) {
                this.commit_rename(cx);
                this.focus.focus(window, cx);
            }
        });
        let blur = cx.on_blur(&input.focus_handle(cx), window, |this, _, cx| {
            this.commit_rename(cx)
        });
        input.focus_handle(cx).focus(window, cx);
        self.renaming = Some(Renaming {
            id,
            input,
            _subscriptions: [submit, blur],
        });
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        let title = renaming.input.read(cx).buffer.text.trim().to_owned();
        let unchanged = self
            .page
            .items
            .iter()
            .any(|item| item.id == renaming.id && *item.title == *title);
        if !title.is_empty() && !unchanged {
            cx.emit(OpenNote::Rename(renaming.id, title.into()));
        }
        cx.notify();
    }

    fn selected_ids(&self) -> Arc<[SessionId]> {
        self.visible_sessions()
            .into_iter()
            .filter(|id| self.selection.ids.contains(id))
            .collect()
    }

    /// Session ids in timeline order, for keyboard and range selection.
    fn visible_sessions(&self) -> Vec<SessionId> {
        self.timeline
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Item { item, .. } => match self.timeline.items[*item].source {
                    Source::Session(index) => Some(self.page.items[index].id.clone()),
                    Source::Event(_) => None,
                },
                _ => None,
            })
            .collect()
    }

    fn visibility(&self, row: usize) -> Visibility {
        let viewport = self.scroll.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return Visibility::Visible;
        }
        if row < self.scroll.logical_scroll_top().item_ix {
            return Visibility::Above;
        }
        match self.scroll.bounds_for_item(row) {
            Some(bounds) if bounds.bottom() <= viewport.top() => Visibility::Above,
            Some(bounds) if bounds.top() >= viewport.bottom() => Visibility::Below,
            Some(_) => Visibility::Visible,
            None => Visibility::Below,
        }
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

    fn scroll_offset(&self) -> (Pixels, Pixels) {
        let offset = -self.scroll.scroll_px_offset_for_scrollbar().y;
        (offset, self.scroll.max_offset_for_scrollbar().y - offset)
    }

    fn render_row(
        &mut self,
        row: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = theme(window);
        let date_grouping = self.view.grouping == Grouping::Date;
        match self.timeline.rows.get(row).cloned() {
            None => div().into_any_element(),
            Some(Row::TopSpacer) => div().h(px(36.)).into_any_element(),
            Some(Row::Heading { label, locale }) => heading(label.clone(), colors)
                .when(
                    row > 0 && self.timeline.heading_for(row - 1).is_some(),
                    |view| view.h(px(HEADING_HEIGHT + HEADING_GAP)).pt(px(HEADING_GAP)),
                )
                .id(("timeline-heading", row))
                .a11y_heading(gpui::SharedString::from(label), 3)
                .when_some(locale, |heading, locale| heading.a11y_language(locale))
                .block_mouse_except_scroll()
                .into_any_element(),
            Some(Row::Now { above, below }) => div()
                .pt(px(above))
                .pb(px(below))
                .child(div().h(px(1.)).w_full())
                .into_any_element(),
            Some(Row::Item { item, .. }) => self.render_item(item, date_grouping, colors, cx),
        }
    }

    /// Overlay element for the red current-time line so the centered timestamp badge never
    /// clips behind the following bucket heading or item row.
    fn now_indicator(&self, cx: &Context<Self>) -> Option<NowIndicatorLayer> {
        let live = self
            .page
            .items
            .iter()
            .any(|item| self.recording.contains(&item.id));
        if live {
            return None;
        }
        let row = self.timeline.now_row()?;
        let offset = match self.timeline.rows.get(row)? {
            Row::Now { above, .. } => NowOffset::Above(*above),
            Row::Item {
                indicator: Some(position),
                ..
            } => NowOffset::Ratio(*position),
            _ => return None,
        };
        Some(NowIndicatorLayer {
            scroll: self.scroll.clone(),
            row,
            offset,
            element: Some(self.now_line_element(cx)),
        })
    }

    /// The red current-time line and centered badge.
    fn now_line_element(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let label = self.timeline.now.map(|now| {
            local_time(now, self.timezone)
                .format(if self.use_24_hour_time {
                    "%H:%M"
                } else {
                    "%-I:%M %p"
                })
                .to_string()
        });
        div()
            .id("current-time")
            .debug_selector(|| "timeline-current-time".into())
            .group("current-time")
            .relative()
            .w_full()
            .h(px(20.))
            .flex()
            .items_center()
            .justify_center()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.now_hovered != *hovered {
                    this.now_hovered = *hovered;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(10.))
                    .h(px(1.))
                    .bg(Hsla::from(rgb(RED_500)).opacity(0.85)),
            )
            .when_some(label, |view, label| {
                view.child(
                    div()
                        .when(self.now_hovered, |badge| {
                            badge.debug_selector(|| "timeline-current-time-badge".into())
                        })
                        .rounded(radius::FULL)
                        .border_1()
                        .border_color(rgb(RED_500))
                        .bg(rgb(RED_500))
                        .px_2()
                        .py(px(2.))
                        .font_family(monospace_font(cx))
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::white())
                        .shadow_xs()
                        .opacity(if self.now_hovered { 1. } else { 0. })
                        .group_hover("current-time", |style| style.opacity(1.))
                        .child(label),
                )
            })
            .into_any_element()
    }

    fn render_item(
        &mut self,
        item: usize,
        date_grouping: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let entry = self.timeline.items[item].clone();
        let now = self.timeline.now.unwrap_or_else(Utc::now);
        let today = local_time(now, self.timezone).date_naive();
        let time = entry
            .start
            .map(|start| {
                timestamp(
                    local_time(start, self.timezone),
                    entry.precision,
                    today.year(),
                    self.use_24_hour_time,
                )
            })
            .unwrap_or_default();
        let muted = entry.start.is_some_and(|start| start > now);
        let upcoming = self
            .timeline
            .upcoming
            .clone()
            .filter(|upcoming| upcoming.item == item);
        let event_opening = match entry.source {
            Source::Event(index) => self.opening.as_ref() == Some(&self.events.events[index].id),
            Source::Session(_) => false,
        };
        let event_ids = match entry.source {
            Source::Event(index) => Some(&self.events.events[index])
                .filter(|event| !event.tracking.is_empty())
                .map(|event| (event.tracking.clone(), event.series.clone())),
            Source::Session(_) => None,
        };
        let (id, title, folder, tags, session) = match entry.source {
            Source::Session(index) => {
                let session = &self.page.items[index];
                (
                    gpui::SharedString::from(session.id.0.clone()),
                    session.title.clone(),
                    if self.show_folder && date_grouping {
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
        let secondary = colors.muted_foreground;
        let renaming = self
            .renaming
            .as_ref()
            .filter(|renaming| session.as_ref() == Some(&renaming.id))
            .map(|renaming| renaming.input.clone());
        let content = div()
            .id(id)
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
            .when(upcoming.is_some(), |view| view.pl_4())
            .when(live, |view| view.pr_10())
            .when(lock_glyph.is_some(), |view| view.pr(px(lock_right + 22.)))
            .cursor_pointer()
            .rounded(radius::LG)
            .overflow_hidden()
            // Selection and recording show without a fill: the selected title is semibold and a
            // recording keeps its red level meter.
            .hover(|style| style.bg(colors.accent.opacity(0.5)))
            .when(muted && !live && upcoming.is_none(), |view| {
                view.opacity(0.65)
            })
            .when_some(session.clone(), |view, session| {
                view.on_mouse_down(
                    gpui::MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.focus.focus(window, cx);
                        let ids = this.selected_ids();
                        let bulk = !ids.is_empty();
                        this.menu = Some(NoteMenu {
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
                        });
                        this.menu_index = 0;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
            })
            // Shipping's timeline items drag into chat (as context) and into notes (as a mention).
            .when_some(session.clone(), |view, session| {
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
                        this.menu = Some(NoteMenu {
                            position: event.position,
                            ids: Arc::from([]),
                            bulk: false,
                            event: Some(event_ids.clone()),
                            lock: None,
                        });
                        this.menu_index = 0;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
            })
            .on_click(cx.listener({
                let source = entry.source;
                move |this, event: &gpui::ClickEvent, window, cx| {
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
                                            let _ = this
                                                .update(cx, |_, cx| cx.emit(OpenNote::Current(id)));
                                        }
                                    })
                                    .detach(),
                                None => cx.emit(OpenNote::Current(id)),
                            }
                        }
                    }
                    cx.notify();
                }
            }))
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
            .child(match renaming {
                Some(input) => div()
                    .h(px(20.))
                    .px_1()
                    .ml(px(-5.))
                    .flex()
                    .items_center()
                    .rounded(radius::SM)
                    .border_1()
                    .border_color(colors.ring)
                    .bg(colors.background)
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(colors.foreground)
                    .child(input),
                None => div()
                    .text_sm()
                    .line_height(px(20.))
                    .truncate()
                    .when(selected, |view| {
                        view.font_weight(gpui::FontWeight::SEMIBOLD)
                    })
                    .child(if title.is_empty() {
                        crate::i18n::t_shared("Untitled", cx)
                    } else {
                        gpui::SharedString::from(title)
                    }),
            })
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
            .when(live, |view| {
                let meter = colors.destructive;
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
                                .text_color(meter)
                                .hover(|style| style.bg(colors.accent))
                                .cursor_pointer()
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(OpenNote::StopListening);
                                }))
                                .child(
                                    div()
                                        .group_hover("sidebar-live-item", |style| style.invisible())
                                        .child(dancing_sticks(
                                            "sidebar-live",
                                            amplitude,
                                            meter,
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
                                                .text_color(meter),
                                        ),
                                ),
                        ),
                )
            })
            .when_some(upcoming.filter(|_| !live), |view, upcoming| {
                view.child(
                    div()
                        .absolute()
                        .top_2()
                        .bottom_2()
                        .left(px(6.))
                        .w(px(2.))
                        .rounded(radius::FULL)
                        .overflow_hidden()
                        .child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .w_full()
                                .h(gpui::relative(upcoming.progress))
                                .rounded(radius::FULL)
                                .bg(colors.destructive),
                        ),
                )
            })
            .into_any_element()
    }

    /// The shipping chip stack above the timeline and the "Now" chip below it.
    fn chips(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> (Option<gpui::Div>, Option<gpui::Div>) {
        if self.view.grouping != Grouping::Date {
            return (None, None);
        }
        let (offset, _) = self.scroll_offset();
        let open_calendar = self.timeline.later && offset <= px(12.);
        let upcoming = self.timeline.upcoming.as_ref().and_then(|upcoming| {
            let row = self.timeline.item_row(upcoming.item)?;
            (self.visibility(row) != Visibility::Visible)
                .then(|| (row, upcoming.label.clone(), upcoming.locale))
        });
        let now = self
            .timeline
            .now_row()
            .map(|row| (row, self.visibility(row)))
            .filter(|_| upcoming.is_none());
        let bottom = now
            .filter(|(_, visibility)| *visibility == Visibility::Below)
            .map(|(row, _)| {
                div()
                    .absolute()
                    .bottom_2()
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(self.now_chip(row, false, colors, cx))
            });
        let now = now.filter(|(_, visibility)| *visibility == Visibility::Above);
        if !open_calendar && upcoming.is_none() && now.is_none() {
            return (None, bottom);
        }
        let top = Some(
            div()
                .absolute()
                .top_1()
                .left_0()
                .right_0()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .when(open_calendar, |view| {
                    let open_calendar = crate::i18n::t_resolved("Open calendar", cx);
                    view.child(
                        chip("open-calendar", colors)
                            .text_color(colors.muted_foreground)
                            .font_weight(crate::ui::theme::MEDIUM)
                            .shadow_xs()
                            .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
                            .child(
                                chip_icon("workspace/Calendar03Icon.svg", 12.)
                                    .text_color(colors.muted_foreground)
                                    .group_hover("open-calendar", |style| {
                                        style.text_color(colors.foreground)
                                    }),
                            )
                            .child(open_calendar.text)
                            .a11y_button(open_calendar.text)
                            .a11y_language(open_calendar.locale)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenNote::Calendar))),
                    )
                })
                .when_some(upcoming, |view, (row, label, locale)| {
                    view.child(
                        chip("upcoming-meeting", colors)
                            .w(px(112.))
                            .justify_center()
                            .border_color(colors.destructive)
                            .bg(colors.destructive)
                            .text_color(colors.destructive_foreground)
                            .font_weight(crate::ui::theme::MEDIUM)
                            .shadow_md()
                            .child(
                                chip_icon("workspace/ArrowUp02IconBold.svg", 12.)
                                    .text_color(colors.destructive_foreground),
                            )
                            .a11y_button(label.clone())
                            .a11y_language(locale)
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.scroll_row_to(row, 0.45);
                                cx.notify();
                            })),
                    )
                })
                .when_some(now, |view, (row, _)| {
                    view.child(self.now_chip(row, true, colors, cx))
                }),
        );
        (top, bottom)
    }

    fn now_chip(
        &self,
        row: usize,
        up: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let arrow = |path| chip_icon(path, 12.).text_color(colors.foreground);
        let now = crate::i18n::t("Now", cx);
        let go_back = crate::i18n::t_resolved("Go back to now", cx);
        chip(if up { "now-up" } else { "now-down" }, colors)
            .text_color(colors.foreground)
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .shadow_md()
            .hover(|style| style.bg(colors.accent))
            .when(up, |view| view.child(arrow("workspace/ArrowUp02Icon.svg")))
            .child(chip_icon("workspace/Sun01Icon.svg", 13.).text_color(rgb(0xfac800)))
            .child(now)
            .when(!up, |view| {
                view.child(arrow("workspace/ArrowDown02Icon.svg"))
            })
            .a11y_button(go_back.text)
            .a11y_language(go_back.locale)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.scroll_row_to(row, 0.5);
                cx.notify();
            }))
    }

    /// Shipping's `sticky` bucket heading: one pins at a time, and the next bucket pushes it up
    /// and out of the timeline, which clips it like the scroll container clips CSS sticky.
    fn sticky_heading(&self, colors: Theme) -> Option<gpui::Div> {
        let top = self.scroll.logical_scroll_top();
        if top.item_ix == 0 && top.offset_in_item <= px(0.) {
            return None;
        }
        let (index, label, end) = self.timeline.sticky(top.item_ix)?;
        if index == top.item_ix && top.offset_in_item <= px(0.) {
            return None;
        }
        let viewport = self.scroll.viewport_bounds();
        // The next bucket pushes this one out when its label, below the heading gap, arrives.
        let shift = end
            .and_then(|end| {
                let gap = match self.timeline.rows.get(end) {
                    Some(Row::Heading { .. }) => HEADING_GAP,
                    _ => 0.,
                };
                Some(self.scroll.bounds_for_item(end)?.top() + px(gap))
            })
            .map_or(px(0.), |top| {
                (top - viewport.top() - px(HEADING_HEIGHT)).min(px(0.))
            });
        Some(
            div().absolute().inset_0().overflow_hidden().child(
                div()
                    .absolute()
                    .top(shift)
                    .left_0()
                    .right_0()
                    .child(heading(label.clone(), colors)),
            ),
        )
    }
}

fn heading(label: Arc<str>, colors: Theme) -> gpui::Div {
    div()
        .h(px(HEADING_HEIGHT))
        .pr_1()
        .pb(px(6.))
        .pl_3()
        .flex()
        .items_end()
        .bg(colors.background)
        .text_color(colors.muted_foreground)
        .text_size(px(14.))
        .line_height(px(18.))
        .font_weight(gpui::FontWeight::BOLD)
        .child(gpui::SharedString::from(label))
}

fn chip(id: &'static str, colors: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .group(id)
        .h_6()
        .flex()
        .items_center()
        .gap_1()
        .px(px(10.))
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.border)
        .bg(colors.card)
        .text_xs()
        .line_height(px(16.))
        .cursor_pointer()
}

fn chip_icon(path: &'static str, size: f32) -> gpui::Svg {
    svg().path(path).size(px(size)).flex_shrink_0()
}

fn fade(color: Hsla) -> gpui::Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(px(28.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(color.opacity(0.), 0.),
            linear_color_stop(color, 1.),
        ))
}

#[derive(Clone, Copy)]
enum NowOffset {
    Above(f32),
    Ratio(f32),
}

struct NowIndicatorLayer {
    scroll: ListState,
    row: usize,
    offset: NowOffset,
    element: Option<gpui::AnyElement>,
}

impl gpui::Element for NowIndicatorLayer {
    type RequestLayoutState = ();
    type PrepaintState = Option<gpui::Bounds<Pixels>>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let mut style = gpui::Style {
            position: gpui::Position::Absolute,
            ..Default::default()
        };
        style.inset.top = px(0.).into();
        style.inset.right = px(0.).into();
        style.inset.bottom = px(0.).into();
        style.inset.left = px(0.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Self::PrepaintState {
        let item_bounds = self.scroll.bounds_for_item(self.row)?;
        let y = match self.offset {
            NowOffset::Above(above) => item_bounds.top() + px(above),
            NowOffset::Ratio(ratio) => item_bounds.top() + item_bounds.size.height * ratio,
        };
        let half = px(10.);
        if y + half < bounds.top() || y - half > bounds.bottom() {
            return None;
        }
        let mut element = self.element.take()?;
        let indicator_bounds = gpui::Bounds::new(
            gpui::point(bounds.left(), y - half),
            gpui::size(bounds.size.width, px(20.)),
        );
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            element.layout_as_root(
                gpui::size(bounds.size.width.into(), px(20.).into()),
                window,
                cx,
            );
            element.prepaint_at(indicator_bounds.origin, window, cx);
        });
        self.element = Some(element);
        Some(indicator_bounds)
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        if prepaint.is_none() {
            return;
        }
        if let Some(element) = &mut self.element {
            window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                element.paint(window, cx);
            });
        }
    }
}

impl Render for LibraryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.centre_row(window);
        let colors = theme(window);
        let (_, remaining) = self.scroll_offset();
        let (chips, bottom_now) = self.chips(colors, cx);
        let sticky = self.sticky_heading(colors);
        let now_indicator = self.now_indicator(cx);
        div()
            .id("timeline")
            .a11y_group(gpui::Role::List, "Timeline")
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                // The rename field takes the keys it handles; the rest must not act on the list.
                if this.renaming.is_some() {
                    if event.keystroke.key == "escape" {
                        this.renaming = None;
                        this.focus.focus(window, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    return;
                }
                if let Some(menu) = &this.menu {
                    let count = menu.labels(cx).len();
                    match event.keystroke.key.as_str() {
                        "escape" => this.menu = None,
                        "down" => this.menu_index = (this.menu_index + 1) % count,
                        "up" => this.menu_index = (this.menu_index + count - 1) % count,
                        "enter" => this.menu_action(this.menu_index, window, cx),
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
            .when_some(now_indicator, |view, layer| view.child(layer))
            .when(remaining > px(12.), |view| {
                view.child(fade(colors.background))
            })
            .when_some(sticky, |view, sticky| view.child(sticky))
            .when_some(chips, |view, chips| view.child(chips))
            .when_some(bottom_now, |view, chip| view.child(chip))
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
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.menu_action(index, window, cx);
                                            }))
                                    },
                                )),
                        ),
                ))
            })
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

    #[gpui::test]
    fn now_indicator_overlay_extends_unclipped_across_following_heading(
        cx: &mut gpui::TestAppContext,
    ) {
        use chrono::Timelike;

        let now = Utc::now();
        let tz = if (2..22).contains(&now.hour()) {
            chrono_tz::UTC
        } else {
            chrono_tz::Pacific::Honolulu
        };
        let event_start = now + chrono::Duration::minutes(30);
        let past_at: Arc<str> = (now - chrono::Duration::days(1)).to_rfc3339().into();
        let events = EventWindow {
            events: Arc::from([super::timeline::TimelineEvent {
                id: "ev-future".into(),
                title: "Future event".into(),
                start: event_start,
                end: Some(event_start + chrono::Duration::hours(1)),
                all_day: false,
                tracking: "".into(),
                series: "".into(),
            }]),
            later: false,
        };
        let page = Arc::new(LibraryPage {
            items: Arc::from([desktop_runtime::SessionSummary {
                id: SessionId("yesterday-note".into()),
                title: "Yesterday note".into(),
                updated_at: past_at.clone(),
                created_at: past_at,
                folder_path: "".into(),
                tag_line: "".into(),
                event_start: "".into(),
                event_end: "".into(),
                has_event: false,
                has_content: false,
            }]),
            offset: 0,
            has_more: false,
        });
        cx.update(crate::ui::theme::UiFonts::init);
        let (library, cx) = cx.add_window_view(|_, cx| LibraryView::new(cx));
        cx.simulate_resize(gpui::size(px(280.), px(400.)));
        library.update(cx, |library, cx| {
            library.set_clock(false, Some(tz), cx);
            library.set_events(events, cx);
            library.set_page(page, cx);
        });
        let mut indicator = None;
        for _ in 0..40 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if let Some(bounds) = cx.debug_bounds("timeline-current-time") {
                indicator = Some(bounds);
                break;
            }
        }
        let indicator = indicator.expect("now indicator bounds rendered");
        let (row_bounds, next_bounds) = library.read_with(cx, |library, _| {
            let now_row = library.timeline.now_row().expect("now row");
            (
                library.scroll.bounds_for_item(now_row).unwrap(),
                library.scroll.bounds_for_item(now_row + 1).unwrap(),
            )
        });
        assert_eq!(indicator.size.height, px(20.));
        assert_eq!(indicator.top(), row_bounds.top() - px(10.));
        assert!(indicator.bottom() > next_bounds.top());
        assert!(cx.debug_bounds("timeline-current-time-badge").is_none());

        let overlap = gpui::point(
            indicator.center().x,
            (next_bounds.top() + indicator.bottom()) * 0.5,
        );
        cx.simulate_mouse_move(overlap, None, gpui::Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let badge = cx
            .debug_bounds("timeline-current-time-badge")
            .expect("hovered now badge bounds rendered");
        assert!(badge.contains(&overlap));
        assert!(badge.bottom() > next_bounds.top());

        cx.simulate_mouse_move(gpui::point(px(1.), px(1.)), None, gpui::Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("timeline-current-time-badge").is_none());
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
            }]),
            later: false,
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
            tree.find(Role::Heading, "Mañana").effective_language(),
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
            ko_tree.find(Role::Heading, "내일").effective_language(),
            Some("ko")
        );

        window.update_view(|host, _, cx| {
            host.library.update(cx, |library, cx| {
                library.set_view(
                    View {
                        grouping: Grouping::Folder,
                        ordering: super::timeline::Ordering::Newest,
                    },
                    cx,
                );
            });
        });
        let folder_tree = window.draw_tree();
        assert_eq!(
            folder_tree.find(Role::Heading, "Clients").raw().language(),
            None
        );
        let no_folder = crate::i18n::t_resolved_for("ko", "No folder");
        assert_eq!(
            folder_tree
                .find(Role::Heading, no_folder.text)
                .effective_language(),
            Some(no_folder.locale)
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
