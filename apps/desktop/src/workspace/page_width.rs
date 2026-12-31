use std::time::{Duration, Instant};

use gpui::{App, Context, Pixels, Size, Task, Window, px, size};

use super::{
    layout::{navigation_column_width, sidebar_column_width},
    navigation::Route,
    shell::WorkspaceView,
};
use crate::platform::windows::{
    FloatingFrame, FloatingPlacement, MAIN_MIN_WIDTH, floating_placement,
    keep_wider_window_on_screen, set_floating_frame,
};

const SLIDE: Duration = Duration::from_millis(200);
const NATIVE_LAG: Duration = Duration::from_millis(80);
const MAXIMIZE_LAG: Duration = Duration::from_secs(1);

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

struct Unclosed {
    widened: Widened,
    maximized: bool,
    changing: Option<Instant>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Beside {
    #[default]
    Home,
    HomeSidebar,
    PageList,
    SettingsNavigation,
    OtherPage,
}

impl Beside {
    fn shown(self) -> f32 {
        f32::from(self == Self::HomeSidebar)
    }
}

#[derive(Clone, Copy)]
struct Resize {
    closed: f32,
    open: f32,
    to: Span,
    asked: Option<Instant>,
}

impl Resize {
    fn expects(&self, width: f32) -> bool {
        [self.closed, self.open]
            .iter()
            .any(|rest| (rest - width).abs() < 1.)
    }

    fn waiting(&self, width: f32, now: Instant) -> bool {
        (self.to.width - width).abs() >= 1.
            && self
                .asked
                .is_some_and(|asked| now.saturating_duration_since(asked) < NATIVE_LAG)
    }
}

#[derive(Clone, Copy)]
struct Slide {
    start: Option<Instant>,
    from: f32,
    to: f32,
    resize: Option<Resize>,
}

impl Slide {
    fn progress(&self, now: Instant) -> f32 {
        self.start.map_or(0., |start| {
            let elapsed = now.saturating_duration_since(start);
            1. - (1. - elapsed.div_duration_f32(SLIDE).min(1.)).powi(3)
        })
    }

    fn shown(&self, now: Instant) -> f32 {
        self.from + (self.to - self.from) * self.progress(now)
    }
}

pub(super) struct SidebarSlide {
    pub shown: f32,
    pub spare: f32,
}

#[derive(Default)]
pub(super) struct PageWidth {
    settings: bool,
    beside: Beside,
    fitted: Option<(bool, f32, Option<Size<Pixels>>)>,
    for_sidebar: Option<Widened>,
    for_page: Option<Widened>,
    unclosed: Option<Unclosed>,
    pending: Option<Span>,
    slide: Option<Slide>,
    native_wait: Option<Task<()>>,
}

fn native_width(window: &Window, cx: &App) -> f32 {
    f32::from(window.viewport_size().width) * crate::zoom::factor(cx)
}

impl WorkspaceView {
    pub(super) fn window_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = native_width(window, cx);
        let resizable = !window.is_fullscreen() && !window.is_maximized();
        let now = cx.background_executor().now();
        let state = &mut self.page_width;
        state.pending = None;
        if let Some(resize) = state.slide.and_then(|slide| slide.resize)
            && (!resizable || !resize.expects(width))
        {
            if resize.asked.is_none() {
                state.unclosed = state.for_sidebar.take().map(|widened| Unclosed {
                    widened,
                    maximized: false,
                    changing: Some(now),
                });
            }
            state.slide = None;
            state.fitted = None;
        }
        if let Some(mut unclosed) = state.unclosed.take()
            && unclosed
                .changing
                .is_none_or(|since| now.saturating_duration_since(since) < MAXIMIZE_LAG)
        {
            let open = unclosed.widened.after.width;
            if resizable && (open - width).abs() < 1. {
                if unclosed.maximized {
                    state.for_sidebar = Some(unclosed.widened);
                    state.fitted = None;
                }
            } else {
                unclosed.maximized |= !resizable;
                unclosed.changing = resizable.then(|| unclosed.changing.unwrap_or(now));
                state.unclosed = Some(unclosed);
            }
        }
        self.fit_page(self.page_width.settings, window, cx);
    }

    pub(super) fn sidebar_sliding(&self) -> bool {
        self.page_width.slide.is_some()
    }

    pub(super) fn slide_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<SidebarSlide> {
        let state = &mut self.page_width;
        let slide = state.slide.as_mut()?;
        let now = cx.background_executor().now();
        let width = native_width(window, cx);
        let mut waiting = slide
            .resize
            .is_some_and(|resize| resize.waiting(width, now));
        if slide.start.is_none() && !waiting {
            slide.start = Some(now);
        }
        let done = slide.progress(now) == 1.;
        if let Some(resize) = &mut slide.resize
            && done
            && resize.asked.is_none()
        {
            resize.asked = Some(now);
            state.pending = Some(resize.to);
            state.for_sidebar = None;
            let wanted = px(resize.to.width / crate::zoom::factor(cx));
            window.resize(size(wanted, window.viewport_size().height));
            waiting = resize.waiting(width, now);
        }
        if done && !waiting {
            state.slide = None;
            return None;
        }
        if !waiting {
            state.native_wait = None;
            window.request_animation_frame();
        } else if state.native_wait.is_none() {
            state.native_wait = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(NATIVE_LAG).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }));
        }
        let shown = slide.shown(now);
        let spare = slide.resize.map_or(0., |Resize { closed, open, .. }| {
            width - closed - (open - closed) * shown
        });
        Some(SidebarSlide {
            shown,
            spare: spare.max(0.) / crate::zoom::factor(cx),
        })
    }

    pub(crate) fn fit_page(&mut self, settings: bool, window: &mut Window, cx: &mut Context<Self>) {
        let route = self.current_route();
        let beside = if settings {
            Beside::SettingsNavigation
        } else if route.custom_sidebar() {
            Beside::PageList
        } else if route != Route::Home {
            Beside::OtherPage
        } else if self.home_sidebar {
            Beside::HomeSidebar
        } else {
            Beside::Home
        };
        let resizable = !window.is_fullscreen() && !window.is_maximized();
        let factor = crate::zoom::factor(cx);
        let screen = window
            .display(cx)
            .map(|display| display.visible_bounds().size);
        let fitted = Some((resizable, factor, screen));
        let state = &mut self.page_width;
        state.settings = settings;
        if state.beside == beside && state.fitted == fitted {
            return;
        }
        state.fitted = fitted;
        let was = std::mem::replace(&mut state.beside, beside);
        let interrupted = state.slide.take();
        state.native_wait = None;
        let start = cx.background_executor().now();
        let toggled = matches!(
            (was, beside),
            (Beside::Home, Beside::HomeSidebar) | (Beside::HomeSidebar, Beside::Home)
        );
        let still = cx.reduce_motion() || (!cx.is_test() && crate::platform::os::reduce_motion());
        let slide = (toggled && !still).then(|| Slide {
            start: Some(start),
            from: interrupted.map_or(was.shown(), |slide| slide.shown(start)),
            to: beside.shown(),
            resize: None,
        });
        if !resizable {
            state.slide = slide;
            return;
        }
        let column = match beside {
            Beside::Home | Beside::OtherPage => 0.,
            Beside::PageList => sidebar_column_width(cx),
            Beside::HomeSidebar | Beside::SettingsNavigation => navigation_column_width(cx),
        };
        let minimum = crate::zoom::set_min_width(window, px(MAIN_MIN_WIDTH + column), cx);
        let minimum = f32::from(minimum) * factor;
        let placement = floating_placement(window, cx).filter(|_| !cfg!(target_os = "linux"));
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) * factor;
        let current = state.pending.unwrap_or(Span {
            x: placement.map_or(0., |placement| placement.frame.x),
            width,
        });
        let now = interrupted
            .and_then(|slide| slide.resize)
            .map_or(current, |resize| resize.to);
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
        let for_sidebar = state.for_sidebar;
        let next = match beside {
            Beside::SettingsNavigation | Beside::PageList => widen(&mut state.for_page, now),
            Beside::HomeSidebar => {
                let left = undo(&mut state.for_page, now);
                widen(&mut state.for_sidebar, left)
            }
            Beside::Home | Beside::OtherPage => {
                let left = undo(&mut state.for_page, now);
                if self.home_sidebar {
                    left
                } else {
                    undo(&mut state.for_sidebar, left)
                }
            }
        };
        let next = Span {
            width: next.width.max(minimum),
            ..next
        };
        let resized = (next.width - now.width).abs() >= 0.5;
        let opening = beside == Beside::HomeSidebar;
        state.slide = slide
            .filter(|slide| slide.from != slide.to && (next.x - now.x).abs() < 1.)
            .map(|slide| Slide {
                start: slide
                    .start
                    .filter(|_| !resized || !opening || (next.width - width).abs() < 1.),
                resize: resized.then(|| Resize {
                    closed: now.width.min(next.width),
                    open: now.width.max(next.width),
                    to: next,
                    asked: opening.then_some(start),
                }),
                ..slide
            });
        if resized && !opening && state.slide.is_some() {
            state.for_sidebar = for_sidebar;
            return;
        }
        let moved = (next.x - current.x).abs() >= 1.;
        if !moved && (next.width - current.width).abs() < 0.5 {
            return;
        }
        state.pending = Some(next);
        match placement {
            Some(placement) if moved => set_floating_frame(window, frame(placement, next), cx),
            _ => {
                window.resize(size(px(next.width / factor), viewport.height));
                keep_wider_window_on_screen(window, px((next.width - width) / factor));
            }
        }
    }
}
