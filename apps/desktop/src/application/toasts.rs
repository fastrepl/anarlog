use std::{
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyWindowHandle, App, AppContext, Background, Context, ElementId,
    Entity, FontWeight, Global, HoverListenerMode, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled, Task,
    WeakEntity, Window, div, linear_color_stop, linear_gradient, prelude::FluentBuilder, px,
    relative, rgb,
};

use crate::ui::a11y::Accessible;
use crate::ui::components::floating;
use crate::ui::theme::{MEDIUM, radius, system_font, theme};

const SUCCESS: Duration = Duration::from_millis(3_000);
const INFO: Duration = Duration::from_millis(4_000);
const WARNING: Duration = Duration::from_millis(6_000);
const ERROR: Duration = Duration::from_millis(5_000);
const ENTER: Duration = Duration::from_millis(70);
const EXIT: Duration = Duration::from_millis(70);
const VISIBLE: usize = 4;
const STACK_OFFSET: f32 = 10.;
const STACK_SCALE_STEP: f32 = 0.035;
const WIDTH: f32 = 320.;
const CARD_PADDING: Pixels = px(10.);
const BUTTON_HEIGHT: Pixels = px(28.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
}

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;
type TimeoutHandler = Rc<dyn Fn(&mut App)>;

#[derive(Clone)]
struct ToastAction {
    label: SharedString,
    locale: Option<&'static str>,
    press: Press,
}

#[derive(Clone)]
enum Press {
    Run(Handler),
    Countdown(Countdown),
}

#[derive(Clone)]
struct Countdown {
    automatic: bool,
    duration: Duration,
    label: Rc<dyn Fn(u64) -> (String, &'static str)>,
    handler: TimeoutHandler,
}

#[derive(Clone)]
pub struct Toast {
    id: SharedString,
    message: SharedString,
    locale: &'static str,
    description: Option<SharedString>,
    tone: Tone,
    loading: bool,
    action: Option<ToastAction>,
    duration: Option<Duration>,
    dismissible: bool,
    dismiss_label: Option<crate::i18n::LocalizedText>,
    action_dismisses: bool,
    on_dismiss: Option<Handler>,
    on_timeout: Option<TimeoutHandler>,
}

impl Toast {
    fn new(tone: Tone, message: impl Into<SharedString>, duration: Option<Duration>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: format!("notification-{}", NEXT.fetch_add(1, Ordering::Relaxed) + 1).into(),
            message: message.into(),
            locale: crate::i18n::SOURCE_LOCALE,
            description: None,
            tone,
            loading: false,
            action: None,
            duration,
            dismissible: true,
            dismiss_label: None,
            action_dismisses: true,
            on_dismiss: None,
            on_timeout: None,
        }
    }

    pub fn info(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Info, message, Some(INFO))
    }

    pub fn success(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Success, message, Some(SUCCESS))
    }

    pub fn warning(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Warning, message, Some(WARNING))
    }

    pub fn error(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Error, message, Some(ERROR))
    }

    pub fn loading(message: impl Into<SharedString>) -> Self {
        Self {
            loading: true,
            ..Self::new(Tone::Info, message, Some(INFO))
        }
    }

    pub fn id(mut self, id: impl Into<SharedString>) -> Self {
        self.id = id.into();
        self
    }

    pub fn locale(mut self, locale: &'static str) -> Self {
        self.locale = crate::i18n::resolve_display_locale(locale);
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.action = Some(ToastAction {
            label: label.into(),
            locale: None,
            press: Press::Run(Rc::new(handler)),
        });
        self
    }

    pub fn localized_action(
        mut self,
        label: crate::i18n::LocalizedText,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.action = Some(ToastAction {
            label: label.text.into(),
            locale: Some(crate::i18n::resolve_display_locale(label.locale)),
            press: Press::Run(Rc::new(handler)),
        });
        self
    }

    pub fn countdown_action(
        mut self,
        label: crate::i18n::LocalizedText,
        duration: Duration,
        counting: impl Fn(u64) -> (String, &'static str) + 'static,
        handler: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.action = Some(ToastAction {
            label: label.text.into(),
            locale: Some(crate::i18n::resolve_display_locale(label.locale)),
            press: Press::Countdown(Countdown {
                automatic: false,
                duration,
                label: Rc::new(counting),
                handler: Rc::new(handler),
            }),
        });
        self
    }

    pub(super) fn automatic_countdown(
        mut self,
        duration: Duration,
        counting: impl Fn(u64) -> (String, &'static str) + 'static,
        handler: impl Fn(&mut App) + 'static,
    ) -> Self {
        self.duration = None;
        self.action = Some(ToastAction {
            label: SharedString::default(),
            locale: None,
            press: Press::Countdown(Countdown {
                automatic: true,
                duration,
                label: Rc::new(counting),
                handler: Rc::new(handler),
            }),
        });
        self
    }

    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = Some(if self.tone == Tone::Error {
            duration.min(ERROR)
        } else {
            duration
        });
        self
    }

    pub fn sticky(mut self) -> Self {
        self.duration = None;
        self
    }

    pub fn dismissible(mut self, dismissible: bool) -> Self {
        self.dismissible = dismissible;
        self
    }

    pub fn dismiss_label(mut self, label: crate::i18n::LocalizedText) -> Self {
        self.dismiss_label = Some(label);
        self
    }

    pub fn keep_on_action(mut self) -> Self {
        self.action_dismisses = false;
        self
    }

    pub fn on_dismiss(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(handler));
        self
    }

    pub fn on_timeout(mut self, handler: impl Fn(&mut App) + 'static) -> Self {
        self.on_timeout = Some(Rc::new(handler));
        self
    }

    pub fn id_ref(&self) -> &SharedString {
        &self.id
    }
}

struct Item {
    toast: Toast,
    remaining: Option<Duration>,
    deadline: Option<Instant>,
    expanded: bool,
    leaving: Option<Instant>,
    counting: Option<Instant>,
    submitted: bool,
}

impl Item {
    fn remaining(&self, now: Instant) -> Option<Duration> {
        match self.deadline {
            Some(deadline) => Some(deadline.saturating_duration_since(now)),
            None => self.remaining,
        }
    }

    fn has_details(&self) -> bool {
        self.toast.description.is_some()
    }

    fn countdown(&self) -> Option<&Countdown> {
        match &self.toast.action.as_ref()?.press {
            Press::Countdown(countdown) => Some(countdown),
            Press::Run(_) => None,
        }
    }

    fn automatic(&self) -> bool {
        self.countdown().is_some_and(|action| action.automatic)
    }
}

pub struct Toasts {
    items: Vec<Item>,
    hovered: bool,
    hidden: bool,
    ticker: Option<Task<()>>,
}

struct ToastStore(Entity<Toasts>);

impl Global for ToastStore {}

#[derive(Default)]
struct WindowStacks(Vec<(AnyWindowHandle, WeakEntity<Toasts>)>);

impl Global for WindowStacks {}

pub fn install(cx: &mut App) -> Entity<Toasts> {
    let toasts = stack(cx);
    cx.set_global(ToastStore(toasts.clone()));
    toasts
}

pub fn stack(cx: &mut App) -> Entity<Toasts> {
    cx.new(|_| Toasts {
        items: Vec::new(),
        hovered: false,
        hidden: false,
        ticker: None,
    })
}

pub fn window_stack(window: AnyWindowHandle, cx: &mut App) -> Entity<Toasts> {
    let toasts = stack(cx);
    let stacks = &mut cx.default_global::<WindowStacks>().0;
    stacks.retain(|(_, stack)| stack.upgrade().is_some());
    stacks.push((window, toasts.downgrade()));
    toasts
}

pub fn error_in(window: AnyWindowHandle, message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    let toast = Toast::error(message.clone()).id(message);
    let stack = cx.try_global::<WindowStacks>().and_then(|stacks| {
        stacks
            .0
            .iter()
            .find(|(handle, _)| *handle == window)
            .and_then(|(_, stack)| stack.upgrade())
    });
    match stack {
        Some(stack) => show_in(&stack, toast, cx),
        None => show(toast, cx),
    }
}

pub fn show(toast: Toast, cx: &mut App) {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return;
    };
    show_in(&store, toast, cx);
}

pub fn show_in(stack: &Entity<Toasts>, toast: Toast, cx: &mut App) {
    stack.update(cx, |toasts, cx| {
        toasts.insert(toast, Instant::now());
        toasts.watch(cx);
        cx.notify();
    });
}

pub fn dismiss(id: &str, cx: &mut App) {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return;
    };
    store.update(cx, |toasts, cx| {
        if toasts.dismiss(id, Instant::now()) {
            toasts.watch(cx);
            cx.notify();
        }
    });
}

pub fn error(message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    show(Toast::error(message.clone()).id(message), cx);
}

pub fn success(message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    show(Toast::success(message.clone()).id(message), cx);
}

pub fn info(message: impl Into<SharedString>, cx: &mut App) {
    let message = message.into();
    show(Toast::info(message.clone()).id(message), cx);
}

impl Toasts {
    fn insert(&mut self, toast: Toast, now: Instant) {
        let mut item = Item {
            remaining: toast.duration,
            deadline: None,
            expanded: true,
            leaving: None,
            counting: None,
            submitted: false,
            toast,
        };
        match self
            .items
            .iter_mut()
            .find(|existing| existing.toast.id == item.toast.id)
        {
            Some(existing) => {
                if existing.toast.loading && item.toast.loading && existing.leaving.is_none() {
                    item.remaining = existing.remaining;
                    item.deadline = existing.deadline;
                }
                item.expanded = existing.expanded;
                *existing = item;
            }
            None => self.items.push(item),
        }
        self.run_timers(now);
    }

    fn run_timers(&mut self, now: Instant) {
        let front = self.items.last().map(|item| item.toast.id.clone());
        self.items.retain(|item| {
            !item.automatic() || (!self.hidden && Some(&item.toast.id) == front.as_ref())
        });
        let held = self.hovered || self.hidden;
        let start = self.items.len().saturating_sub(VISIBLE);
        let front = self.items.len().saturating_sub(1);
        let stacked = front > start && !self.hovered;
        for (index, item) in self.items.iter_mut().enumerate() {
            if index < start || (stacked && index != front) {
                item.counting = None;
            }
            let run = !held && item.leaving.is_none() && item.counting.is_none();
            match item.deadline {
                Some(deadline) if !run => {
                    item.remaining = Some(deadline.saturating_duration_since(now));
                    item.deadline = None;
                }
                None if run => item.deadline = item.remaining.map(|remaining| now + remaining),
                _ => {}
            }
        }
    }

    fn hover(&mut self, hovered: bool, now: Instant) {
        self.hovered = hovered;
        self.run_timers(now);
    }

    fn hide(&mut self, hidden: bool, now: Instant) {
        self.hidden = hidden;
        if hidden {
            self.hovered = false;
            self.stop_countdowns();
        }
        self.run_timers(now);
    }

    fn stop_countdowns(&mut self) {
        for item in &mut self.items {
            item.counting = None;
        }
    }

    pub(crate) fn set_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.hidden != hidden {
            self.hide(hidden, Instant::now());
            self.watch(cx);
        }
    }

    fn dismiss(&mut self, id: &str, now: Instant) -> bool {
        if let Some(index) = self
            .items
            .iter()
            .position(|item| item.toast.id == id && item.automatic())
        {
            self.items.remove(index);
            if self.items.is_empty() {
                self.hovered = false;
            }
            return true;
        }
        match self
            .items
            .iter_mut()
            .find(|item| item.toast.id.as_ref() == id && item.leaving.is_none())
        {
            Some(item) => {
                if let Some(deadline) = item.deadline.take() {
                    item.remaining = Some(deadline.saturating_duration_since(now));
                }
                item.leaving = Some(now);
                true
            }
            None => false,
        }
    }

    fn toggle_countdown(&mut self, id: &str, now: Instant) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| {
            item.toast.id.as_ref() == id && item.leaving.is_none() && item.countdown().is_some()
        }) else {
            return false;
        };
        item.counting = match item.counting {
            Some(_) => None,
            None => Some(now),
        };
        self.run_timers(now);
        true
    }

    #[cfg(test)]
    fn expire(&mut self, now: Instant) -> Vec<TimeoutHandler> {
        self.expire_at(now, now)
    }

    fn expire_at(&mut self, now: Instant, automatic_now: Instant) -> Vec<TimeoutHandler> {
        let mut timed_out = Vec::new();
        for item in self
            .items
            .iter_mut()
            .filter(|item| item.leaving.is_none() && !item.submitted)
        {
            let filled = item.countdown().and_then(|countdown| {
                let now = if countdown.automatic {
                    automatic_now
                } else {
                    now
                };
                item.counting
                    .filter(|started| now >= *started + countdown.duration)
                    .map(|_| countdown.handler.clone())
            });
            if let Some(handler) = filled {
                if item.automatic() {
                    item.submitted = true;
                } else {
                    item.leaving = Some(now);
                }
                timed_out.push(handler);
            } else if item.deadline.is_some_and(|deadline| deadline <= now) {
                item.deadline = None;
                item.remaining = Some(Duration::ZERO);
                item.leaving = Some(now);
                timed_out.extend(item.toast.on_timeout.clone());
            }
        }
        self.items
            .retain(|item| item.leaving.is_none_or(|left| now < left + EXIT));
        if self.items.is_empty() {
            self.hovered = false;
        }
        timed_out
    }

    fn busy(&self) -> bool {
        self.items.iter().any(|item| {
            item.deadline.is_some() || item.leaving.is_some() || item.counting.is_some()
        })
    }

    fn watch(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_some() || !self.busy() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let Ok((busy, timed_out)) = this.update(cx, |this, cx| {
                    let timed_out = this.expire_at(Instant::now(), cx.background_executor().now());
                    cx.notify();
                    let busy = this.busy();
                    if !busy {
                        this.ticker = None;
                    }
                    (busy, timed_out)
                }) else {
                    break;
                };
                cx.update(|cx| {
                    for handler in timed_out {
                        handler(cx);
                    }
                });
                if !busy {
                    break;
                }
            }
        }));
    }

    fn close(&mut self, id: SharedString, cx: &mut Context<Self>) {
        if self.dismiss(&id, Instant::now()) {
            self.watch(cx);
            cx.notify();
        }
    }

    fn press_countdown(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        if let Some(item) = self
            .items
            .iter_mut()
            .find(|item| item.toast.id == id && item.automatic())
        {
            if item.submitted || item.leaving.is_some() || item.counting.is_none() {
                return false;
            }
            item.submitted = true;
            let handler = item.countdown().unwrap().handler.clone();
            cx.defer(move |cx| handler(cx));
            cx.notify();
            return true;
        }
        let pressed = self.toggle_countdown(id, Instant::now());
        if pressed {
            self.watch(cx);
            cx.notify();
        }
        pressed
    }

    pub(crate) fn time_left(&self, id: &str) -> Option<Duration> {
        self.items
            .iter()
            .find(|item| item.toast.id.as_ref() == id && item.leaving.is_none())
            .and_then(|item| item.remaining(Instant::now()))
    }

    pub(crate) fn showing(&self, id: &str) -> bool {
        self.items
            .iter()
            .any(|item| item.toast.id.as_ref() == id && item.leaving.is_none())
    }

    #[cfg(test)]
    pub(crate) fn has_active_action(&self, id: &str) -> bool {
        self.items.iter().any(|item| {
            item.toast.id.as_ref() == id && item.leaving.is_none() && item.toast.action.is_some()
        })
    }
}

pub(crate) fn hide_for_lock(cx: &mut App) {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return;
    };
    store.update(cx, |toasts, cx| toasts.set_hidden(true, cx));
}

pub(crate) fn time_left(id: &str, cx: &App) -> Option<Duration> {
    cx.try_global::<ToastStore>()?.0.read(cx).time_left(id)
}

pub(crate) fn is_showing(id: &str, cx: &App) -> bool {
    cx.try_global::<ToastStore>()
        .is_some_and(|store| store.0.read(cx).showing(id))
}

#[cfg(test)]
pub(crate) fn trigger_action(id: &str, window: &mut Window, cx: &mut App) -> bool {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return false;
    };
    let action = store.read(cx).items.iter().find_map(|item| {
        (item.toast.id.as_ref() == id && item.leaving.is_none())
            .then(|| {
                item.toast
                    .action
                    .as_ref()
                    .map(|action| (action.press.clone(), item.toast.action_dismisses))
            })
            .flatten()
    });
    let Some((press, close)) = action else {
        return false;
    };
    let handler = match press {
        Press::Run(handler) => handler,
        Press::Countdown(_) => {
            return store.update(cx, |this, cx| this.press_countdown(id, cx));
        }
    };
    handler(window, cx);
    if close {
        let id = SharedString::from(id.to_owned());
        store.update(cx, |this, cx| this.close(id, cx));
    }
    true
}

fn tone_color(tone: Tone, colors: &crate::ui::theme::Theme) -> Hsla {
    match tone {
        Tone::Info => rgb(0x2b7fff).into(),
        Tone::Success => rgb(0x009966).into(),
        Tone::Warning => rgb(0xe17100).into(),
        Tone::Error => colors.alert_foreground,
    }
}

fn button(
    id: SharedString,
    label: SharedString,
    primary: bool,
    colors: &crate::ui::theme::Theme,
) -> gpui::Stateful<gpui::Div> {
    let button = div()
        .id(id)
        .min_h(BUTTON_HEIGHT)
        .min_w_0()
        .px_3()
        .py(px(4.))
        .rounded(radius::FULL)
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .line_height(px(16.))
        .font_weight(MEDIUM)
        .cursor_pointer()
        .a11y_button(label.clone())
        .child(
            div()
                .when(primary, |label| {
                    label.debug_selector(|| "toast-action-label".into())
                })
                .child(label),
        );
    if primary {
        button.text_color(colors.background)
    } else {
        button
            .text_color(colors.foreground.opacity(0.6))
            .hover(|style| style.text_color(colors.foreground))
    }
}

impl Toasts {
    fn card(
        &self,
        item: &Item,
        depth: usize,
        stacked: bool,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = theme(window);
        let toast = &item.toast;
        let id = toast.id.clone();
        let behind = stacked && depth > 0;
        let expanded = item.expanded && !behind;
        let remaining = item.remaining(now);
        let color = tone_color(toast.tone, &colors);
        let fill = div().w_full().h_full().rounded(radius::FULL).bg(color);
        let fill = if toast.loading {
            fill.with_animation(
                ElementId::Name(format!("toast-pulse-{id}").into()),
                Animation::new(Duration::from_millis(1_200)).repeat(),
                |fill, delta| fill.h(relative(0.4 + 0.6 * (delta * 2. - 1.).abs())),
            )
            .into_any_element()
        } else {
            fill.into_any_element()
        };
        let bar = div()
            .debug_selector(|| "toast-accent".into())
            .ml_2()
            .w(px(3.))
            .flex_none()
            .flex()
            .items_center()
            .child(fill);
        let toggle = {
            let id = id.clone();
            cx.listener(move |this: &mut Self, _, _, cx| {
                if let Some(item) = this
                    .items
                    .iter_mut()
                    .find(|item| item.toast.id == id && item.has_details())
                {
                    item.expanded = !item.expanded;
                    cx.notify();
                }
            })
        };
        let store = cx.entity().downgrade();
        let run = move |id: SharedString, handler: Option<Handler>, close: bool| {
            let store = store.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                if let Some(handler) = &handler {
                    handler(window, cx);
                }
                if close {
                    let _ = store.update(cx, |this, cx| this.close(id.clone(), cx));
                }
            }
        };
        let mut actions = Vec::new();
        if !behind {
            if let Some(action) = toast.action.clone() {
                let counting = item
                    .counting
                    .zip(item.countdown())
                    .map(|(started, countdown)| {
                        let now = if countdown.automatic {
                            cx.background_executor().now()
                        } else {
                            now
                        };
                        let elapsed = now
                            .saturating_duration_since(started)
                            .min(countdown.duration);
                        let seconds = (countdown.duration - elapsed).as_millis().div_ceil(1_000);
                        let filled = elapsed.as_secs_f32()
                            / countdown.duration.as_secs_f32().max(f32::EPSILON);
                        ((countdown.label)(seconds.max(1) as u64), filled)
                    });
                let (label, locale) = match &counting {
                    _ if item.submitted => {
                        let checking = crate::i18n::t_resolved("Checking…", cx);
                        (checking.text.into(), Some(checking.locale))
                    }
                    Some(((text, locale), _)) => (
                        SharedString::from(text.clone()),
                        Some(crate::i18n::resolve_display_locale(locale)),
                    ),
                    None => (action.label, action.locale),
                };
                let left = match counting {
                    Some((_, filled)) => (!cx.reduce_motion()).then_some(filled),
                    None => remaining.zip(toast.duration).map(|(left, total)| {
                        (left.as_secs_f32() / total.as_secs_f32().max(f32::EPSILON)).clamp(0., 1.)
                    }),
                };
                let fill = move |opacity: f32| -> Background {
                    let fill = colors.foreground.opacity(opacity);
                    match left {
                        Some(left) => linear_gradient(
                            90.,
                            linear_color_stop(fill, left),
                            linear_color_stop(colors.muted_foreground, left),
                        ),
                        None => fill.into(),
                    }
                };
                let button = button(format!("toast-action-{id}").into(), label, true, &colors)
                    .when(item.automatic(), |button| {
                        button.debug_selector(|| "record-countdown".into())
                    })
                    .bg(fill(1.))
                    .hover(move |style| style.bg(fill(0.9)))
                    .when_some(locale, |button, locale| button.a11y_language(locale));
                actions.push(match action.press {
                    Press::Run(handler) => {
                        button.on_click(run(id.clone(), Some(handler), toast.action_dismisses))
                    }
                    Press::Countdown(_) => {
                        let id = id.clone();
                        button.on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.press_countdown(&id, cx);
                        }))
                    }
                });
            }
            if toast.dismissible {
                let dismiss = toast
                    .dismiss_label
                    .unwrap_or_else(|| crate::i18n::t_resolved("Dismiss", cx));
                actions.push(
                    button(
                        format!("toast-dismiss-{id}").into(),
                        dismiss.text.into(),
                        false,
                        &colors,
                    )
                    .a11y_language(dismiss.locale)
                    .when(!item.automatic(), |button| {
                        button.debug_selector(|| "toast-dismiss".into())
                    })
                    .when(item.automatic(), |button| {
                        let id = id.clone();
                        button
                            .debug_selector(|| "cancel-countdown".into())
                            .relative()
                            .child(
                                gpui::canvas(
                                    |bounds, window, _| {
                                        window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)
                                    },
                                    move |_, hitbox, window, cx| {
                                        window.defer(cx, move |window, cx| {
                                            if !hitbox.is_hovered_at(hitbox.bounds.center(), window)
                                            {
                                                self::dismiss(&id, cx);
                                            }
                                        });
                                    },
                                )
                                .absolute()
                                .inset_0(),
                            )
                    })
                    .on_click(run(id.clone(), toast.on_dismiss.clone(), true)),
                );
            }
        }
        let scale = (1. - depth as f32 * STACK_SCALE_STEP).max(0.88);
        let width = (window.viewport_size().width - px(32.)).min(px(WIDTH));
        let card = div()
            .id(SharedString::from(format!("toast-{id}")))
            .a11y_status_language(
                toast.message.clone(),
                toast.tone == Tone::Error,
                toast.locale,
            )
            .when_some(toast.description.clone(), |card, text| {
                card.aria_description(text)
            })
            .when(item.has_details() && !behind, |card| {
                card.aria_expanded(expanded)
            })
            .relative()
            .w(if behind { width * scale } else { width })
            .overflow_hidden()
            .rounded(BUTTON_HEIGHT / 2. + CARD_PADDING + floating::BORDER)
            .border(floating::BORDER)
            .border_color(colors.border.opacity(0.7))
            .bg(colors.popover)
            .text_color(colors.popover_foreground)
            .shadow_md()
            .when(!behind, |card| card.on_click(toggle))
            .when(behind, |card| {
                card.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(STACK_OFFSET))
                        .occlude(),
                )
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .px(CARD_PADDING)
                    .py(px(12.))
                    .when(item.has_details(), |header| header.cursor_pointer())
                    .child(bar)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(toast.message.clone()),
                            )
                            .when_some(
                                toast.description.clone().filter(|_| expanded),
                                |text, description| {
                                    text.child(
                                        div()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.muted_foreground)
                                            .child(description),
                                    )
                                },
                            ),
                    ),
            )
            .when(!actions.is_empty(), |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(CARD_PADDING)
                        .pb(CARD_PADDING)
                        .children(actions),
                )
            });
        let leaving = item.leaving.map(|left| now.saturating_duration_since(left));
        let wrapper = div()
            .relative()
            .flex()
            .justify_center()
            .when(stacked, |wrapper| {
                wrapper
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(-STACK_OFFSET * depth as f32))
            })
            .when(stacked && depth == 0, |wrapper| wrapper.relative().top_0())
            .child(card);
        match leaving {
            Some(elapsed) => {
                let start = (elapsed.as_secs_f32() / EXIT.as_secs_f32()).min(1.);
                wrapper
                    .with_animation(
                        ElementId::Name(format!("toast-leave-{id}").into()),
                        Animation::new(EXIT.saturating_sub(elapsed).max(Duration::from_millis(1))),
                        move |wrapper, delta| wrapper.opacity(1. - (start + (1. - start) * delta)),
                    )
                    .into_any_element()
            }
            None => wrapper
                .with_animation(
                    ElementId::Name(format!("toast-enter-{id}").into()),
                    Animation::new(ENTER),
                    move |wrapper, delta| {
                        let wrapper = wrapper.opacity(delta);
                        if stacked && depth > 0 {
                            wrapper
                        } else {
                            wrapper.top(px(20. * (1. - delta)))
                        }
                    },
                )
                .into_any_element(),
        }
    }
}

impl Render for Toasts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        if let Some(item) = self.items.last_mut()
            && item.automatic()
            && item.leaving.is_none()
            && item.counting.is_none()
        {
            item.counting = Some(cx.background_executor().now());
            self.watch(cx);
        }
        let start = self.items.len().saturating_sub(VISIBLE);
        let count = self.items.len() - start;
        let stacked = count > 1 && !self.hovered;
        let shown = if stacked { self.items.len() - 1 } else { start };
        if self.items[shown..].iter().any(|item| {
            (item.deadline.is_some() || item.counting.is_some()) && item.toast.action.is_some()
        }) {
            window.request_animation_frame();
        }
        let cards = (start..self.items.len())
            .map(|index| {
                let depth = self.items.len() - index - 1;
                self.card(&self.items[index], depth, stacked, now, window, cx)
            })
            .collect::<Vec<_>>();
        div()
            .absolute()
            .right(px(16.))
            .bottom(px(16.))
            .font_family(system_font(cx))
            .when(count > 0, |root| {
                root.child(
                    div()
                        .id("toast-stack")
                        .relative()
                        .flex()
                        .flex_col()
                        .when(!stacked, |stack| stack.gap(px(8.)))
                        .occlude()
                        .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            if this.hovered != *hovered {
                                this.hover(*hovered, Instant::now());
                                this.watch(cx);
                                cx.notify();
                            }
                        }))
                        .children(cards),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Toasts {
        Toasts {
            items: Vec::new(),
            hovered: false,
            hidden: false,
            ticker: None,
        }
    }

    #[gpui::test]
    fn toast_accent_sits_four_pixels_left_of_the_action_label(cx: &mut gpui::TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (_, cx) = cx.add_window_view(|_, cx| {
            let mut toasts = store();
            toasts.insert(
                Toast::info("Note deleted")
                    .action("Undo", |_, _| {})
                    .sticky(),
                cx.background_executor().now(),
            );
            toasts
        });
        let accent = cx.debug_bounds("toast-accent").unwrap();
        let label = cx.debug_bounds("toast-action-label").unwrap();
        assert!((label.left() - accent.left() - px(4.)).abs() <= px(1.));
    }

    #[test]
    fn toasts_expire_by_tone_and_replace_by_id() {
        let start = Instant::now();
        let mut toasts = store();
        toasts.insert(Toast::success("Saved").id("a"), start);
        toasts.insert(
            Toast::error("Failed")
                .id("b")
                .duration(Duration::from_secs(60)),
            start,
        );
        toasts.insert(Toast::info("Loading").id("c").sticky(), start);
        toasts.insert(Toast::warning("Careful").id("d"), start);

        let leaving = |toasts: &Toasts, id: &str| {
            toasts
                .items
                .iter()
                .any(|item| item.toast.id.as_ref() == id && item.leaving.is_some())
        };
        toasts.expire(start + Duration::from_secs(3));
        assert!(leaving(&toasts, "a"));
        assert_eq!(
            toasts.items[0].remaining(start + Duration::from_secs(3)),
            Some(Duration::ZERO),
            "a toast leaving on timeout shows its timer ran out"
        );
        assert!(!leaving(&toasts, "b"));
        toasts.expire(start + Duration::from_secs(5));
        assert!(leaving(&toasts, "b"));
        assert!(!leaving(&toasts, "d"), "a warning lasts six seconds");
        toasts.expire(start + Duration::from_secs(6));
        assert!(leaving(&toasts, "d"));
        toasts.expire(start + Duration::from_secs(10));
        let ids = toasts
            .items
            .iter()
            .map(|item| item.toast.id.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["c"], "a sticky toast stays");

        toasts.insert(
            Toast::info("Replaced").id("c"),
            start + Duration::from_secs(10),
        );
        assert_eq!(toasts.items.len(), 1);
        assert_eq!(toasts.items[0].toast.message.as_ref(), "Replaced");
        assert!(toasts.dismiss("c", start + Duration::from_secs(10)));
        assert!(!toasts.dismiss("c", start + Duration::from_secs(10)));
    }

    #[test]
    fn toasts_time_out_by_default_and_hold_while_hovered_or_hidden() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let showing = |toasts: &Toasts| {
            toasts
                .items
                .iter()
                .filter(|item| item.leaving.is_none())
                .map(|item| item.toast.id.to_string())
                .collect::<Vec<_>>()
        };
        let mut toasts = store();
        toasts.insert(
            Toast::info("Updated to Anarlog 2.0.14")
                .id("info")
                .on_timeout(|_| {}),
            start,
        );
        toasts.insert(Toast::loading("Downloading (10%)").id("download"), start);
        toasts.insert(
            Toast::error("Quit paused")
                .id("opt-out")
                .sticky()
                .on_timeout(|_| {}),
            start,
        );

        toasts.hover(true, at(1));
        toasts.insert(Toast::loading("Downloading (50%)").id("download"), at(2));
        toasts.expire(at(30));
        assert_eq!(showing(&toasts), ["info", "download", "opt-out"]);

        toasts.hover(false, at(30));
        assert!(toasts.expire(at(32)).is_empty());
        assert_eq!(showing(&toasts), ["info", "download", "opt-out"]);
        assert_eq!(
            toasts.expire(at(33)).len(),
            1,
            "info's timeout handler runs"
        );
        assert_eq!(
            showing(&toasts),
            ["opt-out"],
            "a sticky toast outlasts every timer"
        );

        toasts.hide(true, at(33));
        toasts.insert(Toast::success("Saved").id("saved"), at(33));
        toasts.expire(at(60));
        assert_eq!(showing(&toasts), ["opt-out", "saved"]);
        toasts.hide(false, at(60));
        toasts.expire(at(63));
        assert_eq!(showing(&toasts), ["opt-out"]);

        toasts.hover(true, at(63));
        assert!(toasts.dismiss("opt-out", at(63)));
        assert!(toasts.expire(at(64)).is_empty());
        toasts.insert(Toast::success("Copied").id("copied"), at(64));
        toasts.expire(at(67));
        assert!(showing(&toasts).is_empty());
    }

    #[gpui::test]
    fn a_countdown_action_acts_only_once_its_gauge_fills_after_a_click(
        cx: &mut gpui::TestAppContext,
    ) {
        let start = cx.executor().now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let restart = || {
            Toast::info("Anarlog 1.2.0 is ready to install")
                .id("update")
                .countdown_action(
                    crate::i18n::LocalizedText::english("Restart"),
                    Duration::from_secs(3),
                    |seconds| (format!("Restarting in {seconds}s"), "en"),
                    |_| {},
                )
        };
        let mut toasts = store();

        toasts.insert(restart(), at(0));
        assert!(toasts.expire(at(10_000)).is_empty());
        assert!(!toasts.showing("update"));

        toasts.insert(restart(), at(10_000));
        assert!(toasts.toggle_countdown("update", at(12_000)));
        assert!(toasts.expire(at(14_900)).is_empty());
        assert!(toasts.showing("update"));
        assert_eq!(toasts.expire(at(15_000)).len(), 1);
        assert!(!toasts.showing("update"));
        assert!(toasts.expire(at(16_000)).is_empty());

        toasts.insert(restart(), at(20_000));
        toasts.toggle_countdown("update", at(22_000));
        assert!(toasts.toggle_countdown("update", at(24_000)));
        assert!(toasts.expire(at(25_900)).is_empty());
        assert!(toasts.showing("update"));
        assert!(toasts.expire(at(26_000)).is_empty(), "it only times out");
        assert!(!toasts.showing("update"));

        toasts.insert(restart(), at(30_000));
        toasts.toggle_countdown("update", at(30_000));
        assert!(toasts.dismiss("update", at(31_000)));
        assert!(toasts.expire(at(40_000)).is_empty());

        toasts.insert(restart(), at(40_000));
        toasts.toggle_countdown("update", at(40_000));
        toasts.hide(true, at(41_000));
        toasts.hide(false, at(42_000));
        assert!(toasts.expire(at(45_000)).is_empty());
        assert!(toasts.showing("update"));
    }

    #[gpui::test]
    fn locking_the_app_holds_the_toasts_without_a_redraw(cx: &mut gpui::TestAppContext) {
        let start = cx.executor().now();
        let store = cx.update(|cx| {
            let store = install(cx);
            store.update(cx, |toasts, _| {
                toasts.insert(
                    Toast::info("Anarlog 1.2.0 is ready to install")
                        .id("update")
                        .countdown_action(
                            crate::i18n::LocalizedText::english("Restart"),
                            Duration::from_secs(3),
                            |seconds| (format!("Restarting in {seconds}s"), "en"),
                            |_| {},
                        ),
                    start,
                );
                assert!(toasts.toggle_countdown("update", start));
            });
            store
        });

        cx.update(crate::application::lock::lock_app);

        let (acted, showing) = cx.update(|cx| {
            store.update(cx, |toasts, _| {
                let acted = toasts.expire(start + Duration::from_secs(10)).len();
                (acted, toasts.showing("update"))
            })
        });
        assert_eq!((acted, showing), (0, true));
    }

    #[gpui::test]
    fn an_error_raised_in_a_note_window_shows_in_that_window(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext;

        cx.update(crate::ui::theme::UiFonts::init);
        let main = cx.update(install);
        let note_window = cx.add_window_view(|_, _| store()).1.window_handle();
        let other_window = cx.add_window_view(|_, _| store()).1.window_handle();
        let note_stack = cx.update(|cx| window_stack(note_window, cx));

        cx.update(|cx| error_in(note_window, "Could not update this setting.", cx));
        cx.update(|cx| error_in(other_window, "Could not start sign-in.", cx));

        cx.update(|cx| {
            assert!(
                note_stack
                    .read(cx)
                    .showing("Could not update this setting.")
            );
            assert!(!main.read(cx).showing("Could not update this setting."));
            assert!(main.read(cx).showing("Could not start sign-in."));
        });
    }

    #[gpui::test]
    fn a_countdown_stops_once_a_newer_toast_covers_its_gauge(cx: &mut gpui::TestAppContext) {
        let start = cx.executor().now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let counting_under = |newer: Toast, leave: Option<u64>| {
            let mut toasts = store();
            toasts.insert(
                Toast::info("Anarlog 1.2.0 is ready to install")
                    .id("update")
                    .countdown_action(
                        crate::i18n::LocalizedText::english("Restart"),
                        Duration::from_secs(3),
                        |seconds| (format!("Restarting in {seconds}s"), "en"),
                        |_| {},
                    ),
                at(0),
            );
            toasts.hover(true, at(0));
            toasts.toggle_countdown("update", at(0));
            toasts.insert(newer, at(1_000));
            if let Some(leave) = leave {
                toasts.hover(false, at(leave));
            }
            let acted = toasts.expire(at(3_000)).len();
            (acted, toasts.showing("update"))
        };

        assert_eq!(
            counting_under(Toast::info("Saved").id("saved"), None),
            (1, false)
        );
        assert_eq!(
            counting_under(Toast::info("Saved").id("saved"), Some(1_500)),
            (0, true)
        );
    }

    #[test]
    fn interrupted_recovery_toast_only_exposes_discard_action_and_closes_when_activated() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        use gpui::{Entity, Role, size};

        struct ToastHost {
            toasts: Entity<Toasts>,
        }

        impl Render for ToastHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.toasts.clone())
            }
        }

        let discarded = Arc::new(AtomicBool::new(false));
        let capture = crate::meeting::recovery::InterruptedCapture {
            session: desktop_runtime::SessionId("session-1".into()),
            transcript: "transcript-1".into(),
            title: "".into(),
            retained: true,
            retries_next_launch: true,
            result: Err(desktop_runtime::ServiceError::Failed(
                "Transcription timed out".into(),
            )),
        };
        let discarded_for_action = discarded.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            size(px(800.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            move |_, cx| {
                let toasts = install(cx);
                let toast = super::super::interrupted_recovery_toast(
                    &capture,
                    move |_, _| {
                        discarded_for_action.store(true, Ordering::SeqCst);
                    },
                    cx,
                );
                show(toast, cx);
                ToastHost { toasts }
            },
        );

        let tree = window.draw_tree();
        assert!(
            tree.try_find(Role::Button, "Dismiss").is_none(),
            "recovery toast must not offer a Dismiss action"
        );
        assert!(
            window.update_view(|host, _, cx| host
                .toasts
                .read(cx)
                .items
                .iter()
                .all(|item| item.remaining(Instant::now()).is_none())),
            "recovery toast must stay sticky without an auto-dismiss timer"
        );
        let discard = tree.find(Role::Button, "Discard");
        assert!(discard.clickable());

        window.press(discard.id);
        assert!(
            discarded.load(Ordering::SeqCst),
            "activating Discard must run the discard handler"
        );

        std::thread::sleep(EXIT + Duration::from_millis(50));
        window
            .platform
            .dispatcher
            .advance_clock(Duration::from_millis(200));
        window.platform.dispatcher.run_until_parked();
        let after = window.draw_tree();
        assert!(after.try_find(Role::Button, "Discard").is_none());
    }
}
