use gpui::{Context, Pixels, Size, Window, px, size};

use super::{layout::folders_column_width, navigation::Route, shell::WorkspaceView};
use crate::platform::windows::{
    FloatingFrame, FloatingPlacement, MAIN_MIN_WIDTH, floating_placement, set_floating_frame,
};

#[derive(Clone, Copy)]
struct Span {
    x: f64,
    width: f32,
}

#[derive(Clone, Copy)]
struct Widened {
    before: Span,
    after: Span,
}

impl Widened {
    fn undo(self, now: Span) -> Option<Span> {
        ((self.after.width - now.width).abs() < 1.).then(|| Span {
            x: if (self.after.x - now.x).abs() < 1. {
                self.before.x
            } else {
                now.x
            },
            ..self.before
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Beside {
    Nothing,
    HomeSidebar,
    SettingsNavigation,
}

#[derive(Default)]
pub(super) struct PageWidth {
    settings: bool,
    fitted: Option<(Beside, bool, f32, Option<Size<Pixels>>)>,
    for_sidebar: Option<Widened>,
    for_settings: Option<Widened>,
    pending: Option<Span>,
}

impl WorkspaceView {
    pub(super) fn window_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_width.pending = None;
        self.fit_page(self.page_width.settings, window, cx);
    }

    pub(crate) fn fit_page(&mut self, settings: bool, window: &mut Window, cx: &mut Context<Self>) {
        let beside = if settings {
            Beside::SettingsNavigation
        } else if self.home_sidebar && self.current_route() == Route::Home {
            Beside::HomeSidebar
        } else {
            Beside::Nothing
        };
        let resizable = !window.is_fullscreen() && !window.is_maximized();
        let factor = crate::zoom::factor(cx);
        let screen = window
            .display(cx)
            .map(|display| display.visible_bounds().size);
        let fitted = Some((beside, resizable, factor, screen));
        let state = &mut self.page_width;
        state.settings = settings;
        if state.fitted == fitted {
            return;
        }
        state.fitted = fitted;
        if !resizable {
            return;
        }
        let column = match beside {
            Beside::Nothing => 0.,
            Beside::HomeSidebar => folders_column_width(cx),
            Beside::SettingsNavigation => f32::from(crate::product::navigation_width()),
        };
        let minimum = crate::zoom::set_min_width(window, px(MAIN_MIN_WIDTH + column), cx);
        let minimum = f32::from(minimum) * factor;
        let placement = floating_placement(window, cx).filter(|_| !cfg!(target_os = "linux"));
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) * factor;
        let now = state.pending.unwrap_or(Span {
            x: placement.map_or(0., |placement| placement.frame.x),
            width,
        });
        let frame = |placement: FloatingPlacement, span: Span| FloatingFrame {
            x: span.x,
            width: placement.frame.width
                + f64::from((span.width - width) / factor) * placement.scale,
            ..placement.frame
        };
        let widen = |widened: &mut Option<Widened>, from: Span| {
            if from.width + 0.5 >= minimum {
                return from;
            }
            let mut after = Span {
                width: minimum,
                ..from
            };
            if let Some(placement) = placement {
                let from = frame(placement, from);
                after.x = FloatingPlacement {
                    frame: from,
                    ..placement
                }
                .x_when_wider(frame(placement, after).width - from.width);
            }
            let before = widened
                .and_then(|widened| widened.undo(from))
                .unwrap_or(from);
            *widened = Some(Widened { before, after });
            after
        };
        let undo = |widened: &mut Option<Widened>, from: Span| {
            widened
                .take()
                .and_then(|widened| widened.undo(from))
                .unwrap_or(from)
        };
        let next = if settings {
            widen(&mut state.for_settings, now)
        } else {
            let left = undo(&mut state.for_settings, now);
            match beside {
                Beside::HomeSidebar => widen(&mut state.for_sidebar, left),
                _ if self.home_sidebar => left,
                _ => undo(&mut state.for_sidebar, left),
            }
        };
        let next = Span {
            width: next.width.max(minimum),
            ..next
        };
        let moved = (next.x - now.x).abs() >= 1.;
        if !moved && (next.width - now.width).abs() < 0.5 {
            return;
        }
        state.pending = Some(next);
        match placement {
            Some(placement) if moved => set_floating_frame(window, frame(placement, next), cx),
            _ => window.resize(size(px(next.width / factor), viewport.height)),
        }
    }
}
