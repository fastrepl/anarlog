use std::{ops::Range, time::Instant};

use gpui::{
    BorderStyle, Bounds, Context, CursorStyle, DispatchPhase, Entity, HitboxBehavior, ListOffset,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window, canvas,
    point, prelude::*, px, quad,
};

use super::{LibraryView, Selection};
use crate::ui::theme::{radius, theme};
use crate::workspace::timeline::{Row, Source};
use desktop_runtime::SessionId;

const DRAG_THRESHOLD: f64 = 4.;
const AUTOSCROLL_RATE: f32 = 12.;
const AUTOSCROLL_MAX: f32 = 1600.;

pub(super) struct Marquee {
    start: Point<Pixels>,
    pub(super) origin: ListOffset,
    pointer: Point<Pixels>,
    keeps: bool,
    toggles: bool,
    pub(super) before: Selection,
    dragging: bool,
    scrolled_at: Option<Instant>,
}

#[derive(Default)]
pub(super) struct UpcomingRows {
    pub(super) top: Pixels,
    pub(super) rows: Vec<(SessionId, Bounds<Pixels>)>,
}

fn before(a: ListOffset, b: ListOffset) -> bool {
    (a.item_ix, a.offset_in_item) < (b.item_ix, b.offset_in_item)
}

fn overlaps(a: &Range<Pixels>, b: Range<Pixels>) -> bool {
    a.start < b.end && b.start < a.end
}

impl LibraryView {
    pub(in crate::workspace) fn marquee_layer(
        library: Entity<Self>,
        cx: &gpui::App,
    ) -> impl IntoElement {
        let header = library.read(cx).header_height();
        let view = library.clone();
        canvas(
            move |bounds, window, cx| {
                let area = view.read(cx).marquee_area(bounds);
                let behavior = if area.is_some() {
                    HitboxBehavior::BlockMouseExceptScroll
                } else {
                    HitboxBehavior::Normal
                };
                (window.insert_hitbox(bounds, behavior), area)
            },
            move |_, (hitbox, area), window, _| {
                if let Some(area) = area {
                    let color = theme(window).foreground;
                    window.set_window_cursor_style(CursorStyle::Arrow);
                    window.paint_quad(quad(
                        area,
                        radius::XS,
                        color.opacity(0.06),
                        px(1.),
                        color.opacity(0.3),
                        BorderStyle::Solid,
                    ));
                }
                let view = library.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                        view.update(cx, |view, cx| view.press_marquee(event, cx));
                    }
                });
                let view = library.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        view.update(cx, |view, cx| view.drag_marquee(event, window, cx));
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        library.update(cx, |view, cx| view.end_marquee(event.position, cx));
                    }
                });
            },
        )
        .absolute()
        .top(header)
        .bottom_0()
        .left_0()
        .right_0()
    }

    pub(super) fn marquee_dragging(&self) -> bool {
        self.marquee
            .as_ref()
            .is_some_and(|marquee| marquee.dragging)
    }

    pub(super) fn update_marquee(&mut self, window: &Window, cx: &gpui::App) {
        let Some(mut marquee) = self.marquee.take() else {
            return;
        };
        if marquee.dragging {
            self.autoscroll(&mut marquee, window, cx);
            match self.marquee_selection(&marquee) {
                Some(selection) => self.selection = selection,
                None => window.request_animation_frame(),
            }
        }
        self.marquee = Some(marquee);
    }

    pub(super) fn cancel_marquee(&mut self, cx: &mut Context<Self>) {
        if let Some(marquee) = self.marquee.take() {
            self.selection = marquee.before;
            cx.notify();
        }
    }

    fn press_marquee(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.marquee_dragging() {
            cx.stop_propagation();
            return;
        }
        if event.button != MouseButton::Left || !self.is_blank(event.position) {
            return;
        }
        let Some(origin) = self.offset_at(event.position.y) else {
            return;
        };
        let toggles = event.modifiers.secondary(cx);
        let keeps = toggles || event.modifiers.shift;
        self.marquee = Some(Marquee {
            start: event.position,
            origin,
            pointer: event.position,
            keeps,
            toggles,
            before: self.selection.clone(),
            dragging: false,
            scrolled_at: None,
        });
        if keeps {
            cx.stop_propagation();
        }
    }

    fn drag_marquee(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(marquee) = &mut self.marquee else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            let pointer = marquee.pointer;
            self.end_marquee(pointer, cx);
            return;
        }
        marquee.pointer = event.position;
        if !marquee.dragging {
            if (event.position - marquee.start).magnitude() <= DRAG_THRESHOLD {
                return;
            }
            marquee.dragging = true;
            self.scrolling_to_top = None;
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn end_marquee(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(mut marquee) = self.marquee.take()
            && marquee.dragging
        {
            marquee.pointer = pointer;
            if let Some(selection) = self.marquee_selection(&marquee) {
                self.selection = selection;
            }
            cx.notify();
        }
    }

    fn is_blank(&self, position: Point<Pixels>) -> bool {
        let list = self.viewport();
        if position.x < list.left() || position.x >= list.right() {
            return true;
        }
        if position.y < list.top() || position.y >= list.bottom() {
            return position.y >= list.bottom();
        }
        self.offset_at(position.y).is_some_and(|at| {
            !matches!(
                self.timeline.rows.get(at.item_ix),
                Some(Row::Item { .. } | Row::Upcoming)
            )
        })
    }

    fn offset_at(&self, y: Pixels) -> Option<ListOffset> {
        let list = self.viewport();
        let y = y.clamp(list.top(), list.bottom());
        let mut end = list.top();
        for item_ix in self.scroll.logical_scroll_top().item_ix..self.keys.len() {
            let row = self.scroll.bounds_for_item(item_ix)?;
            if y < row.bottom() {
                return Some(ListOffset {
                    item_ix,
                    offset_in_item: y - row.top(),
                });
            }
            end = row.bottom();
        }
        Some(ListOffset {
            item_ix: self.keys.len(),
            offset_in_item: y - end,
        })
    }

    fn position_of(&self, at: ListOffset) -> Pixels {
        let list = self.viewport();
        if at.item_ix < self.scroll.logical_scroll_top().item_ix {
            return list.top();
        }
        let top = if at.item_ix < self.keys.len() {
            self.scroll.bounds_for_item(at.item_ix).map(|row| row.top())
        } else {
            self.keys
                .len()
                .checked_sub(1)
                .and_then(|last| self.scroll.bounds_for_item(last))
                .map(|row| row.bottom())
        };
        top.map_or(list.bottom(), |top| top + at.offset_in_item)
            .clamp(list.top(), list.bottom())
    }

    fn marquee_area(&self, layer: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
        let marquee = self.marquee.as_ref().filter(|marquee| marquee.dragging)?;
        let list = self.viewport();
        let origin = self.position_of(marquee.origin);
        let pointer = marquee.pointer.y.clamp(list.top(), list.bottom());
        let inside = |x: Pixels| x.clamp(layer.left(), layer.right());
        let (start, end) = (inside(marquee.start.x), inside(marquee.pointer.x));
        Some(Bounds::from_corners(
            point(start.min(end), origin.min(pointer)),
            point(start.max(end), origin.max(pointer)),
        ))
    }

    fn marquee_selection(&self, marquee: &Marquee) -> Option<Selection> {
        let (origin, pointer) = (marquee.origin, self.offset_at(marquee.pointer.y)?);
        let upward = before(pointer, origin);
        let (from, to) = if upward {
            (pointer, origin)
        } else {
            (origin, pointer)
        };
        let (start, end) = (marquee.start.x, marquee.pointer.x);
        let across = start.min(end)..start.max(end);
        let list = self.viewport();
        let on_rows = overlaps(&across, list.left()..list.right());
        let last = to.item_ix + usize::from(to.offset_in_item > px(0.));
        let mut hits = Vec::new();
        for row in from.item_ix..last.min(self.timeline.rows.len()) {
            match self.timeline.rows[row] {
                Row::Item { item } => {
                    if on_rows && let Source::Session(index) = self.timeline.items[item].source {
                        hits.push(self.page.items[index].id.clone());
                    }
                }
                Row::Upcoming => {
                    let upcoming = self.upcoming_rows.borrow();
                    let down = Range {
                        start: if row == from.item_ix {
                            from.offset_in_item
                        } else {
                            px(0.)
                        },
                        end: if row == to.item_ix {
                            to.offset_in_item
                        } else {
                            Pixels::MAX
                        },
                    };
                    for &item in self
                        .timeline
                        .upcoming
                        .iter()
                        .flatten()
                        .flat_map(|day| &day.items)
                    {
                        if let Source::Session(index) = self.timeline.items[item].source
                            && let id = &self.page.items[index].id
                            && let Some((_, bounds)) = upcoming.rows.iter().find(|row| &row.0 == id)
                            && overlaps(&across, bounds.left()..bounds.right())
                            && overlaps(
                                &down,
                                bounds.top() - upcoming.top..bounds.bottom() - upcoming.top,
                            )
                        {
                            hits.push(id.clone());
                        }
                    }
                }
                Row::Section { .. } | Row::Heading { .. } => {}
            }
        }
        let mut selection = marquee.before.clone();
        if !marquee.keeps {
            selection.ids.clear();
        }
        for id in &hits {
            if !(marquee.toggles && selection.ids.remove(id)) {
                selection.ids.insert(id.clone());
            }
        }
        if upward {
            hits.reverse();
        }
        if let (Some(first), Some(last)) = (hits.first(), hits.last()) {
            selection.anchor = Some(first.clone());
            selection.cursor = Some(last.clone());
        }
        Some(selection)
    }

    fn autoscroll(&self, marquee: &mut Marquee, window: &Window, cx: &gpui::App) {
        let list = self.viewport();
        let y = marquee.pointer.y;
        let past = (y - list.bottom().max(marquee.start.y)).max(px(0.))
            + (y - list.top().min(marquee.start.y)).min(px(0.));
        let above = self.scroll.scroll_px_offset_for_scrollbar().y;
        let below = self.remaining_scroll().max(px(0.));
        if past == px(0.)
            || (past < px(0.) && above >= px(0.))
            || (past > px(0.) && below <= px(0.))
        {
            marquee.scrolled_at = None;
            return;
        }
        let now = cx.background_executor().now();
        if let Some(last) = marquee.scrolled_at.replace(now) {
            let speed = (f32::from(past) * AUTOSCROLL_RATE).clamp(-AUTOSCROLL_MAX, AUTOSCROLL_MAX);
            let step = speed * now.saturating_duration_since(last).as_secs_f32();
            self.scroll.scroll_by(px(step).clamp(above, below));
        }
        window.request_animation_frame();
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

    use chrono::Utc;
    use desktop_runtime::{LibraryPage, RuntimeHandle, SessionSummary};
    use gpui::{Modifiers, VisualTestContext, size};

    use super::*;
    use crate::workspace::{
        library::{OpenNote, RowKey, tests::note},
        shell::tests::{settle, shortcut_workspace},
    };

    struct Home {
        runtime: RuntimeHandle,
        library: Entity<LibraryView>,
        events: Rc<RefCell<Vec<OpenNote>>>,
        _directory: tempfile::TempDir,
    }

    fn past(count: i64) -> Vec<SessionSummary> {
        let start = Utc::now() - chrono::Duration::days(400);
        (0..count)
            .map(|index| {
                note(
                    &format!("note-{index}"),
                    start - chrono::Duration::seconds(index),
                )
            })
            .collect()
    }

    fn open(
        cx: &mut gpui::TestAppContext,
        notes: Vec<SessionSummary>,
        width: f32,
    ) -> (Home, &mut VisualTestContext) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, cx) = shortcut_workspace(cx, directory.path());
        cx.simulate_resize(size(px(width), px(760.)));
        let library = workspace.read_with(cx, |workspace, _| workspace.library.clone());
        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&library, move |_, event: &OpenNote, _| {
                recorded.borrow_mut().push(event.clone())
            })
            .detach()
        });
        let home = Home {
            runtime,
            library,
            events,
            _directory: directory,
        };
        home.show(notes, cx);
        (home, cx)
    }

    impl Home {
        fn show(&self, notes: Vec<SessionSummary>, cx: &mut VisualTestContext) {
            let page = Arc::new(LibraryPage {
                items: notes.into(),
                offset: 0,
                has_more: false,
            });
            self.library
                .update(cx, |library, cx| library.set_page(page, cx));
            cx.run_until_parked();
        }

        fn row(&self, id: &str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
            self.library.read_with(cx, |library, _| {
                let row = library
                    .keys
                    .iter()
                    .position(|key| matches!(key, RowKey::Session(row) if row.0.as_ref() == id))
                    .unwrap();
                library.scroll.bounds_for_item(row).unwrap()
            })
        }

        fn selected(&self, cx: &mut VisualTestContext) -> Vec<String> {
            self.library.read_with(cx, |library, _| {
                library
                    .selected_ids()
                    .iter()
                    .map(|id| id.0.to_string())
                    .collect()
            })
        }

        fn close(self) {
            let _ = futures::executor::block_on(self.runtime.shutdown());
        }
    }

    fn press(at: Point<Pixels>, modifiers: Modifiers, cx: &mut VisualTestContext) {
        cx.simulate_mouse_down(at, MouseButton::Left, modifiers);
    }

    fn drag(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
    }

    fn redraw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx)
        });
    }

    fn release(at: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn dragging_from_either_gutter_selects_the_rows_the_box_touches(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(8), 980.);
        let (first, third) = (home.row("note-0", cx), home.row("note-2", cx));
        let left = point(px(60.), first.top() + px(10.));

        press(left, Modifiers::none(), cx);
        drag(left + point(px(3.), px(0.)), cx);
        assert!(
            !home
                .library
                .read_with(cx, |view, _| view.marquee_dragging())
        );
        drag(point(first.left() - px(4.), third.top() + px(1.)), cx);
        assert!(
            home.selected(cx).is_empty(),
            "the box is still in the gutter"
        );
        drag(point(first.left() + px(20.), third.top() + px(1.)), cx);
        assert_eq!(home.selected(cx), ["note-0", "note-1", "note-2"]);
        drag(point(first.left() + px(20.), first.bottom() - px(1.)), cx);
        assert_eq!(home.selected(cx), ["note-0"], "shrinking lets rows go");
        release(point(first.left() + px(20.), third.top() - px(1.)), cx);
        assert_eq!(home.selected(cx), ["note-0", "note-1"]);
        assert!(home.events.borrow().is_empty(), "nothing opened");

        cx.simulate_keystrokes("backspace");
        assert!(matches!(
            home.events.borrow().as_slice(),
            [OpenNote::DeleteSelected(ids)] if ids.len() == 2
        ));
        home.close();
    }

    #[gpui::test]
    fn dragging_upward_from_the_right_gutter_selects_the_same_rows(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(8), 980.);
        let (first, third) = (home.row("note-0", cx), home.row("note-2", cx));
        press(
            point(first.right() + px(60.), third.bottom() - px(1.)),
            Modifiers::none(),
            cx,
        );
        drag(point(first.right() - px(4.), first.bottom() + px(1.)), cx);
        assert_eq!(home.selected(cx), ["note-1", "note-2"]);
        home.close();
    }

    #[gpui::test]
    fn a_narrow_window_starts_the_box_under_the_last_note(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(4), 500.);
        let last = home.row("note-3", cx);
        press(
            last.bottom_right() + point(px(-20.), px(40.)),
            Modifiers::none(),
            cx,
        );
        drag(point(last.center().x, last.top() - px(1.)), cx);
        assert_eq!(home.selected(cx), ["note-2", "note-3"]);
        home.close();
    }

    #[gpui::test]
    fn a_press_on_a_row_still_opens_or_drags_the_note(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(4), 500.);
        let row = home.row("note-1", cx).center();
        let below = row + point(px(0.), px(80.));
        press(row, Modifiers::none(), cx);
        drag(below, cx);
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        assert!(home.selected(cx).is_empty());
        release(below, cx);
        assert!(home.events.borrow().is_empty());

        cx.simulate_click(row, Modifiers::none());
        assert!(matches!(
            home.events.borrow().as_slice(),
            [OpenNote::Current(id)] if id.0.as_ref() == "note-1"
        ));
        home.close();
    }

    #[gpui::test]
    fn modifiers_keep_the_selection_and_escape_restores_it(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(6), 980.);
        let secondary = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let [zero, one, two, four] =
            ["note-0", "note-1", "note-2", "note-4"].map(|id| home.row(id, cx).center());
        let gutter = point(px(60.), one.y);

        cx.simulate_click(zero, secondary);
        cx.simulate_click(one, secondary);
        press(gutter, Modifiers::shift(), cx);
        drag(two, cx);
        assert_eq!(home.selected(cx), ["note-0", "note-1", "note-2"]);
        cx.simulate_keystrokes("escape");
        assert_eq!(home.selected(cx), ["note-0", "note-1"]);
        drag(four, cx);
        release(four, cx);
        assert_eq!(home.selected(cx), ["note-0", "note-1"], "cancelled");

        press(gutter, secondary, cx);
        drag(two, cx);
        release(two, cx);
        assert_eq!(home.selected(cx), ["note-0", "note-2"], "toggled");

        press(gutter, Modifiers::none(), cx);
        drag(two, cx);
        assert_eq!(home.selected(cx), ["note-1", "note-2"], "replaced");
        cx.simulate_mouse_move(two, None, Modifiers::none());
        drag(four, cx);
        assert_eq!(
            home.selected(cx),
            ["note-1", "note-2"],
            "released elsewhere"
        );

        cx.simulate_click(gutter, Modifiers::none());
        assert!(home.selected(cx).is_empty(), "a blank click clears");
        home.close();
    }

    #[gpui::test]
    fn escape_does_not_reselect_a_note_that_left_and_came_back(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(6), 980.);
        let secondary = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let [one, five] = ["note-1", "note-5"].map(|id| home.row(id, cx).center());
        cx.simulate_click(five, secondary);
        press(point(px(60.), one.y), Modifiers::shift(), cx);
        drag(one, cx);
        assert_eq!(home.selected(cx), ["note-1", "note-5"]);
        home.show(past(5), cx);
        home.show(past(6), cx);
        cx.simulate_keystrokes("escape");
        assert!(home.selected(cx).is_empty());
        home.close();
    }

    #[gpui::test]
    fn the_box_keeps_its_first_row_while_the_list_scrolls_or_grows(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(60), 980.);
        let first = home.row("note-1", cx);
        press(point(px(60.), first.center().y), Modifiers::none(), cx);
        drag(point(first.center().x, first.bottom() + px(1.)), cx);
        cx.simulate_event(gpui::ScrollEvent {
            position: first.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1000.))),
            ..Default::default()
        });
        let wheeled = home.selected(cx);
        assert_eq!(wheeled[0], "note-1");
        assert!(wheeled.len() > 15, "{}", wheeled.len());

        drag(point(first.center().x, px(759.)), cx);
        let reached = (0..200).any(|_| {
            cx.executor().advance_clock(Duration::from_millis(50));
            redraw(cx);
            home.selected(cx).len() == 59
        });
        assert!(reached, "autoscroll reaches the end");

        let mut notes = past(60);
        let mut moved = notes.remove(5);
        moved.created_at = (Utc::now() - chrono::Duration::days(399))
            .to_rfc3339()
            .into();
        notes.insert(0, moved);
        home.show(notes, cx);
        redraw(cx);
        let selected = home.selected(cx);
        assert_eq!((selected[0].as_str(), selected.len()), ("note-1", 58));
        home.close();
    }

    #[gpui::test]
    fn notes_pass_behind_the_home_bar_without_getting_in_its_way(cx: &mut gpui::TestAppContext) {
        let (home, cx) = open(cx, past(60), 980.);
        let bar = cx.debug_bounds("chat-cta").unwrap();
        let below = point(bar.center().x, bar.bottom() + px(6.));
        let behind = (0..60)
            .map(|index| format!("note-{index}"))
            .find(|id| {
                let row = home.row(id, cx);
                row.top() <= below.y && row.bottom() > below.y
            })
            .expect("a note behind the bar");
        cx.simulate_click(below, Modifiers::none());
        assert!(home.events.borrow().is_empty(), "the bar keeps its clicks");

        press(
            point(px(60.), home.row("note-1", cx).center().y),
            Modifiers::none(),
            cx,
        );
        drag(bar.center(), cx);
        assert!(!home.selected(cx).contains(&behind), "stops at the bar");
        cx.simulate_keystrokes("escape");

        home.library.update(cx, |library, cx| {
            library.set_active(Some(SessionId(behind.as_str().into())), cx)
        });
        cx.run_until_parked();
        redraw(cx);
        assert!(home.row(&behind, cx).bottom() <= bar.top(), "revealed");

        cx.simulate_event(gpui::ScrollEvent {
            position: bar.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-9000.))),
            ..Default::default()
        });
        assert!(
            home.row("note-59", cx).bottom() <= bar.top(),
            "the last note clears it"
        );
        home.close();
    }

    #[gpui::test]
    fn notes_in_the_upcoming_card_join_the_box(cx: &mut gpui::TestAppContext) {
        let now = Utc::now();
        let mut prep = note("prep", now - chrono::Duration::days(3));
        prep.event_start = (now + chrono::Duration::hours(2)).to_rfc3339().into();
        let mut notes = past(2);
        notes.push(prep);
        let (home, cx) = open(cx, notes, 980.);
        let last = home.row("note-1", cx);
        press(point(px(60.), last.center().y), Modifiers::none(), cx);
        drag(point(last.left() + px(30.), px(60.)), cx);
        assert_eq!(
            home.selected(cx),
            ["note-0", "note-1"],
            "beside the entries"
        );
        drag(point(last.center().x, px(60.)), cx);
        assert_eq!(home.selected(cx), ["prep", "note-0", "note-1"]);
        home.close();
    }

    #[gpui::test]
    fn a_note_that_leaves_the_upcoming_card_mid_drag_leaves_the_box(cx: &mut gpui::TestAppContext) {
        let now = Utc::now();
        let at = |hours| -> Arc<str> { (now + chrono::Duration::hours(hours)).to_rfc3339().into() };
        let mut prep = note("prep", now - chrono::Duration::days(3));
        (prep.event_start, prep.event_end) = (at(1), at(2));
        let (home, cx) = open(cx, vec![prep.clone()], 980.);
        let connect = home
            .runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO calendars (id, name, enabled) VALUES ('work', 'Work', 1)"
                            .into(),
                        Vec::new(),
                    )
                    .await
                    .map_err(|error| {
                        desktop_runtime::ServiceError::Failed(error.to_string().into())
                    })
            })
            .unwrap();
        futures::executor::block_on(connect.receive()).unwrap();
        settle(cx, |cx| {
            home.library
                .read_with(cx, |library, _| library.events.connected)
        });
        press(point(px(60.), px(55.)), Modifiers::none(), cx);
        drag(point(px(490.), px(70.)), cx);
        assert_eq!(home.selected(cx), ["prep"]);

        (prep.event_start, prep.event_end) = (at(-2), at(-1));
        home.show(vec![prep], cx);
        redraw(cx);
        assert!(home.selected(cx).is_empty());
        home.close();
    }
}
