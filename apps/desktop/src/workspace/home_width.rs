use gpui::{Context, Pixels, Size, Window, px, size};

use super::{layout::folders_column_width, navigation::Route, shell::WorkspaceView};
use crate::platform::windows::{
    FloatingFrame, MAIN_MIN_WIDTH, floating_placement, set_floating_frame,
};

#[derive(Clone, Copy)]
struct Span {
    x: f64,
    width: f32,
}

#[derive(Default)]
pub(super) struct HomeWidth {
    fitted: Option<(bool, bool, f32, Option<Size<Pixels>>)>,
    widened: Option<(Span, Span)>,
    pending: Option<Span>,
}

impl WorkspaceView {
    pub(super) fn window_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.home_width.pending = None;
        self.fit_home(window, cx);
    }

    pub(crate) fn fit_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let beside = self.home_sidebar && self.current_route() == Route::Home;
        let resizable = !window.is_fullscreen() && !window.is_maximized();
        let factor = crate::zoom::factor(cx);
        let screen = window
            .display(cx)
            .map(|display| display.visible_bounds().size);
        let fitted = Some((beside, resizable, factor, screen));
        if self.home_width.fitted == fitted {
            return;
        }
        self.home_width.fitted = fitted;
        if !resizable {
            return;
        }
        let column = if beside { folders_column_width(cx) } else { 0. };
        let minimum = crate::zoom::set_min_width(window, px(MAIN_MIN_WIDTH + column), cx);
        let minimum = f32::from(minimum) * factor;
        let placement = floating_placement(window, cx).filter(|_| !cfg!(target_os = "linux"));
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) * factor;
        let now = self.home_width.pending.unwrap_or(Span {
            x: placement.map_or(0., |placement| placement.frame.x),
            width,
        });
        let before = self
            .home_width
            .widened
            .filter(|(_, after)| (after.width - now.width).abs() < 1.)
            .map(|(before, after)| Span {
                x: if (after.x - now.x).abs() < 1. {
                    before.x
                } else {
                    now.x
                },
                ..before
            });
        let native = |target: f32| {
            f64::from((target - width) / factor) * placement.map_or(0., |placement| placement.scale)
        };
        let next = if beside && now.width + 0.5 < minimum {
            let next = Span {
                x: placement.map_or(0., |placement| placement.x_when_wider(native(minimum))),
                width: minimum,
            };
            self.home_width.widened = Some((before.unwrap_or(now), next));
            next
        } else if !self.home_sidebar
            && self.home_width.widened.take().is_some()
            && let Some(before) = before
        {
            Span {
                width: before.width.max(minimum),
                ..before
            }
        } else {
            return;
        };
        self.home_width.pending = Some(next);
        match placement {
            Some(placement) if (next.x - now.x).abs() >= 1. => set_floating_frame(
                window,
                FloatingFrame {
                    x: next.x,
                    width: placement.frame.width + native(next.width),
                    ..placement.frame
                },
                cx,
            ),
            _ => window.resize(size(px(next.width / factor), viewport.height)),
        }
    }
}
