use std::{cell::Cell, rc::Rc, time::Instant};

use gpui::{
    App, Bounds, Pixels, SpringConfig, SpringState, Window, canvas, point, prelude::*, px, rems,
    size,
};

use super::{NoteTab, Theme};
use crate::ui::{
    components::{raised_fill, raised_shadow},
    direction::is_rtl,
    theme::{MEDIUM, radius},
};

const SPRING: SpringConfig = SpringConfig {
    stiffness: 676.,
    damping: 52.,
    mass: 1.,
};

pub(super) struct TabSlide {
    start: Instant,
    from: Vec<(NoteTab, SpringState)>,
    to: NoteTab,
}

impl TabSlide {
    pub(super) fn new(
        previous: Option<&Self>,
        tabs: &[NoteTab],
        current: &NoteTab,
        to: NoteTab,
        now: Instant,
    ) -> Self {
        let from = tabs
            .iter()
            .map(|tab| {
                let state = previous
                    .and_then(|slide| slide.state(tab, now))
                    .unwrap_or_else(|| rest(tab, current));
                (tab.clone(), state)
            })
            .collect();
        Self {
            start: now,
            from,
            to,
        }
    }

    fn state(&self, tab: &NoteTab, now: Instant) -> Option<SpringState> {
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32();
        self.from
            .iter()
            .find(|(from, _)| from == tab)
            .map(|(_, state)| SPRING.step(*state, rest(tab, &self.to).position, elapsed))
    }

    pub(super) fn share(&self, tab: &NoteTab, now: Instant) -> Option<f32> {
        self.state(tab, now)
            .map(|state| state.position.clamp(0., 1.))
    }

    pub(super) fn running(&self, tabs: &[NoteTab], current: &NoteTab, now: Instant) -> bool {
        self.to == *current
            && self.from.iter().map(|(tab, _)| tab).eq(tabs)
            && self.from.iter().any(|(tab, _)| {
                self.state(tab, now).is_some_and(|state| {
                    !SPRING.is_settled(state, rest(tab, current).position, 0.004)
                })
            })
    }
}

fn rest(tab: &NoteTab, current: &NoteTab) -> SpringState {
    SpringState {
        position: if tab == current { 1. } else { 0. },
        velocity: 0.,
    }
}

pub(super) struct TabPill {
    shares: Vec<f32>,
    opacity: f32,
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl TabPill {
    pub(super) fn new(mut shares: Vec<f32>, opacity: f32) -> Self {
        let total: f32 = shares.iter().sum();
        shares.iter_mut().for_each(|share| *share /= total);
        Self {
            shares,
            opacity,
            bounds: Rc::default(),
        }
    }

    pub(super) fn measure(&self) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + use<> {
        let shares = self.shares.clone();
        let pill = self.bounds.clone();
        move |children, _, _| {
            let Some((origin, tabs)) = children.split_first() else {
                return;
            };
            let mut left = px(0.);
            let mut right = px(0.);
            let mut before: f32 = 0.;
            let mut across: Vec<_> = tabs.iter().zip(&shares).collect();
            if is_rtl() {
                across.reverse();
            }
            for (tab, share) in across {
                let after = (before + share).min(1.);
                left +=
                    (tab.left() - origin.left()) * ((1. - before).powi(2) - (1. - after).powi(2));
                right += (tab.right() - origin.left()) * (after.powi(2) - before.powi(2));
                before = after;
            }
            if let Some(tab) = tabs.first() {
                pill.set(Bounds::new(
                    point(left, tab.top() - origin.top()),
                    size(right - left, tab.size.height),
                ));
            }
        }
    }

    pub(super) fn paint(self, colors: Theme) -> impl IntoElement {
        canvas(
            |_, _, _| {},
            move |origin, (), window, _| {
                let mut bounds = self.bounds.get();
                bounds.origin += origin.origin;
                let shadows = raised_shadow(colors).into_iter().map(|mut shadow| {
                    shadow.color = shadow.color.opacity(self.opacity);
                    shadow
                });
                window.paint_drop_shadows(
                    bounds,
                    radius::clamped_quad_radii(radius::FULL, bounds.size),
                    radius::SMOOTHING,
                    &shadows.collect::<Vec<_>>(),
                );
                window.paint_quad(radius::pill_fill(
                    bounds,
                    raised_fill(colors, false).opacity(self.opacity),
                ));
            },
        )
        .absolute()
        .top_0()
        .left_0()
    }
}

pub(super) fn icon_size(tab: &NoteTab) -> f32 {
    if *tab == NoteTab::Memos { 14. } else { 16. }
}

pub(super) fn label_width(label: &str, window: &Window) -> Pixels {
    let mut style = window.text_style();
    style.font_weight = MEDIUM;
    let size = rems(0.75).to_pixels(window.rem_size());
    label
        .lines()
        .map(|line| {
            window
                .text_system()
                .shape_line(
                    line.to_owned().into(),
                    size,
                    &[style.to_run(line.len())],
                    None,
                )
                .width()
                .ceil()
        })
        .fold(px(0.), Pixels::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn a_right_to_left_interface_mirrors_the_sliding_pill(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let room = 200.;
        let pill = |rtl: bool, cx: &mut gpui::VisualTestContext| {
            let bounds = [(2., 60.), (64., 26.), (92., 90.)].map(|(left, width)| {
                let left = if rtl { room - left - width } else { left };
                Bounds::new(point(px(left), px(2.)), size(px(width), px(24.)))
            });
            let children = [&[Bounds::default()], &bounds[..]].concat();
            let pill = TabPill::new(vec![0.3, 0., 0.7], 1.);
            cx.update(|window, cx| {
                crate::i18n::set_locale(if rtl { "ar" } else { "en" }, cx);
                pill.measure()(children, window, cx);
                crate::i18n::set_locale("en", cx);
            });
            pill.bounds.get()
        };
        let english = pill(false, cx);
        let arabic = pill(true, cx);
        assert!((arabic.left() - (px(room) - english.right())).abs() < px(0.01));
        assert!((arabic.right() - (px(room) - english.left())).abs() < px(0.01));
    }
}
