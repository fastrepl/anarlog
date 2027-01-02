use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, AnyWindowHandle, App, AppContext, Background, Bounds,
    BoxShadow, Context, DispatchPhase, ElementId, Entity, FocusHandle, FontWeight, Global,
    HitboxBehavior, HoverListenerMode, Hsla, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Point, Render,
    SharedString, Size, StatefulInteractiveElement, Styled, Subscription, Task, TextRun,
    WeakEntity, Window, WindowId, canvas, div, ease_out_quint, linear_color_stop, linear_gradient,
    point, prelude::FluentBuilder, px, relative, rgb, size, svg,
};

use crate::ui::a11y::Accessible;
use crate::ui::components::{BUTTON_HEIGHT, floating};
use crate::ui::theme::{MEDIUM, Theme, radius, system_font, theme};
use crate::ui::wrapped_text::wrapped_text;

const SUCCESS: Duration = Duration::from_millis(3_000);
const INFO: Duration = Duration::from_millis(4_000);
const WARNING: Duration = Duration::from_millis(6_000);
const ERROR: Duration = Duration::from_millis(5_000);
const ENTER: Duration = Duration::from_millis(240);
const EXIT: Duration = Duration::from_millis(220);
const VISIBLE: usize = 4;
const STACK_OFFSET: f32 = 10.;
const STACK_SCALE_STEP: f32 = 0.035;
const WIDTH: Pixels = px(320.);
const MIN_WIDTH: Pixels = px(200.);
const COLLAPSIBLE_WIDTH: Pixels = px(384.);
const EDGE: Pixels = px(16.);
const GAP: Pixels = px(8.);
const INSET: Pixels = px(16.);
const BUTTON_PADDING: Pixels = px(10.);
const CLOSE_SIZE: Pixels = px(32.);
const TINT: f32 = 0.08;
const TINT_HEIGHT: Pixels = px(48.);
const DOT: Pixels = px(2.);
const PILL_HEIGHT: Pixels = px(50.);
const COMPACT: Pixels = px(36.);
const TALL: Pixels = px(180.);
const FIELD_START: Pixels = px(64.);
const REACTION: Duration = Duration::from_millis(250);
const SETTLE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
}

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;
type TimeoutHandler = Rc<dyn Fn(&mut App)>;
type CountdownHandler = Rc<dyn Fn(bool, &mut App)>;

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
    handler: CountdownHandler,
}

#[derive(Clone)]
pub struct Toast {
    id: SharedString,
    alert: Option<u64>,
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
    pinned: bool,
    on_dismiss: Option<Handler>,
    on_timeout: Option<TimeoutHandler>,
    _relabel: Option<Rc<Subscription>>,
}

impl Toast {
    fn new(tone: Tone, message: impl Into<SharedString>, duration: Option<Duration>) -> Self {
        Self {
            id: format!("notification-{}", Self::next()).into(),
            alert: None,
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
            pinned: false,
            on_dismiss: None,
            on_timeout: None,
            _relabel: None,
        }
    }

    fn next() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed) + 1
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
                handler: Rc::new(move |_, cx| handler(cx)),
            }),
        });
        self
    }

    pub(super) fn automatic_countdown(
        mut self,
        duration: Duration,
        counting: impl Fn(u64) -> (String, &'static str) + 'static,
        handler: impl Fn(bool, &mut App) + 'static,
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

    pub fn pinned(mut self) -> Self {
        self.pinned = true;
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

    fn element_id(&self) -> SharedString {
        match self.alert {
            Some(alert) => format!("toast-{}-{alert}", self.id),
            None => format!("toast-{}", self.id),
        }
        .into()
    }

    fn enter_id(&self) -> SharedString {
        format!("toast-enter-{}", self.id).into()
    }
}

struct Item {
    toast: Toast,
    fronted: bool,
    remaining: Option<Duration>,
    deadline: Option<Instant>,
    expanded: bool,
    opened: bool,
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

    fn waits(&self) -> bool {
        self.toast.duration.is_none() && !self.toast.dismissible && !self.automatic()
    }

    fn automatic(&self) -> bool {
        self.countdown().is_some_and(|action| action.automatic)
    }
}

pub struct Toasts {
    items: Vec<Item>,
    hovered: bool,
    hidden: bool,
    covered: HashSet<SharedString>,
    hint: Option<SharedString>,
    ticker: Option<Task<()>>,
    tight: bool,
    notice_focus: Option<[FocusHandle; 2]>,
    return_focus: Option<FocusHandle>,
    room: Cell<Option<Pixels>>,
    right: Cell<Option<Pixels>>,
    moved: Cell<Option<Instant>>,
    early: Cell<bool>,
    pointer: Cell<Option<Point<Pixels>>>,
    rested: Cell<Option<Point<Pixels>>>,
    parked: bool,
    settling: Option<Task<()>>,
}

struct ToastStore(Entity<Toasts>);

impl Global for ToastStore {}

#[derive(Default)]
struct WindowStacks(Vec<(AnyWindowHandle, WeakEntity<Toasts>)>);

impl Global for WindowStacks {}

#[derive(Default)]
struct KeptClear(RefCell<HashMap<WindowId, Kept>>);

#[derive(Default)]
struct Kept {
    controls: Vec<Bounds<Pixels>>,
    fields: Vec<Bounds<Pixels>>,
    draft: Option<Bounds<Pixels>>,
    side_panel: Option<Bounds<Pixels>>,
    behind_chat: Option<Bounds<Pixels>>,
}

impl Global for KeptClear {}

#[derive(Default)]
struct DraftInset(RefCell<HashMap<WindowId, Pixels>>);

impl Global for DraftInset {}

#[derive(Default)]
struct Covered(RefCell<HashMap<WindowId, HashSet<SharedString>>>);

impl Global for Covered {}

#[derive(Default)]
struct Hints(RefCell<HashMap<WindowId, Toast>>);

impl Global for Hints {}

fn hint_toast(message: &'static str, cx: &App) -> Toast {
    let text = crate::i18n::t_resolved(message, cx);
    Toast::warning(text.text)
        .locale(text.locale)
        .id(text.text)
        .sticky()
}

pub fn repeat_hint(message: &'static str, window: &Window, cx: &mut App) {
    show_for(window.window_handle(), hint_toast(message, cx), cx);
}

pub fn hint(message: &'static str, cx: &App) -> impl IntoElement {
    let toast = hint_toast(message, cx);
    canvas(
        move |_, window, cx| {
            if let Some(hints) = cx.try_global::<Hints>() {
                hints
                    .0
                    .borrow_mut()
                    .insert(window.window_handle().window_id(), toast);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
}

pub fn stands_in_for(id: impl Into<SharedString>) -> impl IntoElement {
    let id = id.into();
    canvas(
        move |bounds, window, cx| {
            if bounds.intersect(&window.content_mask().bounds) == bounds
                && let Some(covered) = cx.try_global::<Covered>()
            {
                covered
                    .0
                    .borrow_mut()
                    .entry(window.window_handle().window_id())
                    .or_default()
                    .insert(id);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

pub fn keep_clear() -> impl IntoElement {
    keep(|kept, bounds| kept.controls.push(bounds))
}

pub fn keep_field_clear() -> impl IntoElement {
    keep(|kept, bounds| kept.fields.push(bounds))
}

pub fn keep_draft_clear() -> impl IntoElement {
    keep(|kept, bounds| kept.draft = Some(bounds))
}

pub fn keep_beside() -> impl IntoElement {
    keep(|kept, bounds| kept.side_panel = Some(bounds))
}

pub(crate) fn keep_clickable_behind_chat() -> impl IntoElement {
    keep(|kept, bounds| kept.behind_chat = Some(bounds))
}

pub(crate) fn take_clickable_behind_chat(window: &Window, cx: &App) -> Option<Bounds<Pixels>> {
    cx.try_global::<KeptClear>()?
        .0
        .borrow_mut()
        .get_mut(&window.window_handle().window_id())?
        .behind_chat
        .take()
}

fn keep(record: impl FnOnce(&mut Kept, Bounds<Pixels>) + 'static) -> impl IntoElement {
    canvas(
        move |bounds, window, cx| {
            let bounds = bounds.intersect(&window.content_mask().bounds);
            if !bounds.is_empty()
                && let Some(kept) = cx.try_global::<KeptClear>()
            {
                let mut kept = kept.0.borrow_mut();
                record(
                    kept.entry(window.window_handle().window_id()).or_default(),
                    bounds,
                );
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

pub fn install(cx: &mut App) -> Entity<Toasts> {
    let toasts = stack(cx);
    cx.set_global(ToastStore(toasts.clone()));
    toasts
}

pub fn stack(cx: &mut App) -> Entity<Toasts> {
    cx.default_global::<KeptClear>();
    cx.default_global::<Covered>();
    cx.default_global::<Hints>();
    cx.default_global::<DraftInset>();
    cx.new(|_| Toasts {
        items: Vec::new(),
        hovered: false,
        hidden: false,
        covered: HashSet::new(),
        hint: None,
        ticker: None,
        tight: false,
        notice_focus: None,
        return_focus: None,
        room: Cell::new(None),
        right: Cell::new(None),
        moved: Cell::new(None),
        early: Cell::new(false),
        pointer: Cell::new(None),
        rested: Cell::new(None),
        parked: false,
        settling: None,
    })
}

pub fn window_stack(window: AnyWindowHandle, cx: &mut App) -> Entity<Toasts> {
    let toasts = stack(cx);
    let stacks = &mut cx.default_global::<WindowStacks>().0;
    stacks.retain(|(_, stack)| stack.upgrade().is_some());
    stacks.push((window, toasts.downgrade()));
    toasts
}

fn stack_of(window: AnyWindowHandle, cx: &App) -> Option<Entity<Toasts>> {
    cx.try_global::<WindowStacks>()?
        .0
        .iter()
        .find(|(handle, _)| *handle == window)
        .and_then(|(_, stack)| stack.upgrade())
}

pub(crate) fn draft_inset(window: &Window, cx: &App) -> Pixels {
    cx.try_global::<DraftInset>()
        .and_then(|insets| {
            insets
                .0
                .borrow()
                .get(&window.window_handle().window_id())
                .copied()
        })
        .unwrap_or_default()
}

pub(crate) fn focus_notice(window: &mut Window, cx: &mut App) -> bool {
    let Some(stack) = stack_of(window.window_handle(), cx)
        .or_else(|| cx.try_global::<ToastStore>().map(|store| store.0.clone()))
    else {
        return false;
    };
    stack.update(cx, |toasts, cx| toasts.focus_notice(window, cx))
}

pub fn show_for(window: AnyWindowHandle, toast: Toast, cx: &mut App) {
    match stack_of(window, cx) {
        Some(stack) => show_in(&stack, toast, cx),
        None => show(toast, cx),
    }
}

pub fn show_latest_for(window: Option<AnyWindowHandle>, toast: Toast, cx: &mut App) {
    let main = cx.try_global::<ToastStore>().map(|store| store.0.clone());
    let Some(target) = window
        .and_then(|window| stack_of(window, cx))
        .or_else(|| main.clone())
    else {
        return;
    };
    let others = cx
        .try_global::<WindowStacks>()
        .into_iter()
        .flat_map(|stacks| &stacks.0)
        .filter_map(|(_, stack)| stack.upgrade())
        .chain(main)
        .filter(|stack| *stack != target)
        .collect::<Vec<_>>();
    for stack in others {
        stack.update(cx, |toasts, cx| toasts.close(toast.id.clone(), cx));
    }
    show_in(&target, toast, cx);
}

pub fn show(toast: Toast, cx: &mut App) {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return;
    };
    show_in(&store, toast, cx);
}

pub fn show_in(stack: &Entity<Toasts>, toast: Toast, cx: &mut App) {
    stack.update(cx, |toasts, cx| {
        if !toasts.showing(&toast.id) {
            toasts.moved.set(None);
            if toast.pinned {
                toasts.parked = true;
                toasts.rested.set(toasts.pointer.get());
            }
        }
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

pub(crate) fn sticky_warning(id: &'static str, message: &'static str, cx: &mut App) {
    let text = crate::i18n::t_resolved(message, cx);
    let mut toast = Toast::warning(text.text)
        .locale(text.locale)
        .id(id)
        .sticky();
    toast._relabel = Some(Rc::new(cx.observe_global::<crate::i18n::LocaleState>(
        move |cx| relabel(id, crate::i18n::t_resolved(message, cx), cx),
    )));
    show(toast, cx);
}

pub(crate) fn relabel(id: &str, message: impl Into<Localized>, cx: &mut App) {
    edit(
        id,
        |toast| (toast.message, toast.locale) = message.into().parts(),
        cx,
    );
}

pub(crate) fn relabel_action(id: &str, label: crate::i18n::LocalizedText, cx: &mut App) {
    edit(
        id,
        |toast| {
            if let Some(action) = &mut toast.action {
                action.label = label.text.into();
                action.locale = Some(label.locale);
            }
        },
        cx,
    );
}

pub(super) fn reword(toast: Toast, cx: &mut App) {
    if !is_showing(&toast.id, cx) {
        return show(toast, cx);
    }
    let id = toast.id.clone();
    edit(&id, |shown| *shown = toast, cx);
}

fn edit(id: &str, change: impl FnOnce(&mut Toast), cx: &mut App) {
    let Some(store) = cx.try_global::<ToastStore>().map(|store| store.0.clone()) else {
        return;
    };
    store.update(cx, |toasts, cx| {
        if let Some(item) = toasts.items.iter_mut().find(|item| item.toast.id == id) {
            change(&mut item.toast);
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

pub struct Localized {
    text: SharedString,
    locale: &'static str,
}

impl Localized {
    pub fn parts(self) -> (SharedString, &'static str) {
        (self.text, self.locale)
    }
}

impl From<crate::i18n::LocalizedText> for Localized {
    fn from(message: crate::i18n::LocalizedText) -> Self {
        Self {
            text: message.text.into(),
            locale: message.locale,
        }
    }
}

impl From<(String, &'static str)> for Localized {
    fn from((text, locale): (String, &'static str)) -> Self {
        Self {
            text: text.into(),
            locale,
        }
    }
}

pub fn localized_error(message: impl Into<Localized>, cx: &mut App) {
    let (text, locale) = message.into().parts();
    show(Toast::error(text.clone()).id(text).locale(locale), cx);
}

pub(super) fn quit_refused(message: impl Into<Localized>, cx: &mut App) {
    let (text, locale) = message.into().parts();
    let mut toast = Toast::error(text.clone()).id(text).locale(locale);
    toast.alert = Some(Toast::next());
    show(toast, cx);
}

pub fn localized_success(message: impl Into<Localized>, cx: &mut App) {
    let (text, locale) = message.into().parts();
    show(Toast::success(text.clone()).id(text).locale(locale), cx);
}

pub fn localized_info(message: impl Into<Localized>, cx: &mut App) {
    let (text, locale) = message.into().parts();
    show(Toast::info(text.clone()).id(text).locale(locale), cx);
}

impl Toasts {
    fn insert(&mut self, toast: Toast, now: Instant) {
        if toast.alert.is_some() {
            self.items
                .retain(|item| item.toast.alert.is_none() || item.toast.id == toast.id);
        }
        let mut item = Item {
            remaining: toast.duration,
            deadline: None,
            expanded: true,
            opened: false,
            leaving: None,
            counting: None,
            submitted: false,
            fronted: false,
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
                item.fronted = existing.fronted;
                *existing = item;
            }
            None => self.items.push(item),
        }
        self.run_timers(now);
    }

    fn run_timers(&mut self, now: Instant) {
        let front = self
            .live()
            .last()
            .map(|&index| self.items[index].toast.id.clone());
        self.items.retain(|item| {
            !item.automatic() || (!self.hidden && Some(&item.toast.id) == front.as_ref())
        });
        let parked = self.parked && self.pinned();
        let held = (self.hovered && !parked) || self.hidden;
        let live = self.live();
        let shown = &live[live.len().saturating_sub(VISIBLE)..];
        let front = shown.last().copied();
        let stacked = shown.len() > 1 && !self.hovered;
        for (index, item) in self.items.iter_mut().enumerate() {
            if !shown.contains(&index) || (stacked && Some(index) != front) {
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

    fn on_screen(&self, item: &Item) -> bool {
        item.leaving.is_none() && !self.covered.contains(&item.toast.id)
    }

    fn pinned(&self) -> bool {
        !self.items.is_empty()
            && self
                .items
                .iter()
                .filter(|item| !self.covered.contains(&item.toast.id))
                .all(|item| item.toast.pinned)
    }

    fn live(&self) -> Vec<usize> {
        let mut live = (0..self.items.len())
            .filter(|&index| self.on_screen(&self.items[index]))
            .collect::<Vec<_>>();
        self.sort(&mut live);
        live
    }

    fn sort(&self, items: &mut [usize]) {
        if self.items.iter().any(|item| self.compact(item)) {
            items.sort_by_key(|&index| {
                let item = &self.items[index];
                item.toast.duration.is_some() || item.automatic()
            });
        }
    }

    fn squeezed(&self, item: &Item) -> bool {
        self.tight && item.waits()
    }

    fn compact(&self, item: &Item) -> bool {
        self.squeezed(item) && !item.opened
    }

    fn front_notice(&self) -> Option<&Item> {
        self.live()
            .last()
            .map(|&index| &self.items[index])
            .filter(|item| self.squeezed(item))
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        let tight = self.tight;
        let Some(item) = self.items.iter_mut().find(|item| item.toast.id == id) else {
            return;
        };
        if tight && item.waits() {
            item.opened = !item.opened;
            self.right.set(None);
            self.moved.set(None);
        } else if item.has_details() {
            item.expanded = !item.expanded;
        }
        cx.notify();
    }

    fn focus_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .live()
            .into_iter()
            .rfind(|&index| self.squeezed(&self.items[index]))
        else {
            return false;
        };
        let notice = self.items.remove(index);
        self.items.push(notice);
        let Some([toggle, _]) = self
            .notice_focus
            .clone()
            .filter(|_| self.front_notice().is_some())
        else {
            return false;
        };
        self.return_focus = window.focused(cx);
        toggle.focus(window, cx);
        cx.notify();
        true
    }

    fn leave_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .notice_focus
            .iter()
            .flatten()
            .any(|focus| focus.is_focused(window))
        {
            match self.return_focus.take() {
                Some(focus) => focus.focus(window, cx),
                None => window.blur(cx),
            }
        }
    }

    fn notice_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        let Some((id, opened)) = self
            .front_notice()
            .map(|item| (item.toast.id.clone(), item.opened))
        else {
            return;
        };
        let Some([toggle, action]) = self.notice_focus.clone() else {
            return;
        };
        let on_action = action.is_focused(window);
        match event.keystroke.key.as_str() {
            "escape" if opened => {
                self.toggle(&id, cx);
                toggle.focus(window, cx);
            }
            "tab" if modifiers.shift && on_action => toggle.focus(window, cx),
            "tab" if !modifiers.shift && opened && !on_action => action.focus(window, cx),
            "escape" | "tab" => self.leave_notice(window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn tighten(&mut self, tight: bool, now: Instant) {
        self.tight = tight;
        self.moved.set(None);
        for item in &mut self.items {
            item.opened = false;
        }
        self.run_timers(now);
    }

    fn cover(&mut self, covered: HashSet<SharedString>, now: Instant) {
        self.covered = covered;
        self.moved.set(None);
        self.release_hover();
        self.run_timers(now);
    }

    fn release_hover(&mut self) {
        if !self
            .items
            .iter()
            .any(|item| item.leaving.is_some() || self.on_screen(item))
        {
            self.hovered = false;
        }
    }

    fn still_at(
        &self,
        spot: &Cell<Option<Point<Pixels>>>,
        pointer: Point<Pixels>,
        within: Duration,
        now: Instant,
    ) -> bool {
        self.moved.get().is_some_and(|moved| now < moved + within)
            && spot
                .get()
                .is_some_and(|spot| (spot - pointer).magnitude() < f64::from(GAP))
    }

    fn strays(&self, click: &gpui::ClickEvent) -> bool {
        self.early.get() && !click.is_keyboard()
    }

    fn landed_under(&self, area: Bounds<Pixels>, now: Instant) -> bool {
        self.pointer.get().is_some_and(|pointer| {
            area.contains(&pointer) && self.still_at(&self.rested, pointer, SETTLE, now)
        })
    }

    fn point(&mut self, pointer: Point<Pixels>, now: Instant) {
        self.pointer.set(Some(pointer));
        if self.parked
            && self
                .rested
                .get()
                .is_none_or(|rested| (rested - pointer).magnitude() >= f64::from(GAP))
        {
            self.parked = false;
            self.run_timers(now);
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
        if let Some(index) = self.items.iter().position(|item| {
            item.toast.id == id && (item.automatic() || self.covered.contains(&item.toast.id))
        }) {
            self.items.remove(index);
            self.release_hover();
            self.run_timers(now);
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
        let mut timed_out: Vec<TimeoutHandler> = Vec::new();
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
                timed_out.push(Rc::new(move |cx| handler(false, cx)));
            } else if item.deadline.is_some_and(|deadline| deadline <= now) {
                item.deadline = None;
                item.remaining = Some(Duration::ZERO);
                item.leaving = Some(now);
                timed_out.extend(item.toast.on_timeout.clone());
            }
        }
        self.items.retain(|item| {
            item.leaving
                .is_none_or(|left| now < left + EXIT && !self.covered.contains(&item.toast.id))
        });
        if self.hovered {
            self.release_hover();
            self.run_timers(now);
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

    pub(crate) fn close(&mut self, id: SharedString, cx: &mut Context<Self>) {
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
            cx.defer(move |cx| handler(true, cx));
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
    pub(crate) fn message(&self, id: &str) -> Option<String> {
        self.items
            .iter()
            .find(|item| item.toast.id.as_ref() == id && item.leaving.is_none())
            .map(|item| item.toast.message.to_string())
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
pub(crate) fn is_showing_in(window: AnyWindowHandle, id: &str, cx: &App) -> bool {
    stack_of(window, cx).is_some_and(|stack| stack.read(cx).showing(id))
}

#[cfg(test)]
pub(crate) fn message(id: &str, cx: &App) -> Option<String> {
    cx.try_global::<ToastStore>()?.0.read(cx).message(id)
}

#[cfg(test)]
pub(crate) fn wording(id: &str, cx: &App) -> Option<[(SharedString, &'static str); 2]> {
    let store = cx.try_global::<ToastStore>()?.0.read(cx);
    let toast = &store
        .items
        .iter()
        .find(|item| item.toast.id.as_ref() == id && item.leaving.is_none())?
        .toast;
    let action = toast.action.as_ref()?;
    Some([
        (toast.message.clone(), toast.locale),
        (action.label.clone(), action.locale?),
    ])
}

#[cfg(test)]
pub(crate) fn can_dismiss(id: &str, cx: &App) -> bool {
    cx.try_global::<ToastStore>().is_some_and(|store| {
        store.0.read(cx).items.iter().any(|item| {
            item.toast.id.as_ref() == id && item.leaving.is_none() && item.toast.dismissible
        })
    })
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

fn tone_color(tone: Tone, colors: &Theme) -> Hsla {
    match tone {
        Tone::Info => rgb(0x2b7fff).into(),
        Tone::Success => rgb(0x009966).into(),
        Tone::Warning => rgb(0xe17100).into(),
        Tone::Error => colors.alert_foreground,
    }
}

fn tint(tone: Tone, radius: Pixels, colors: &Theme) -> impl IntoElement {
    let color = tone_color(tone, colors);
    canvas(
        |_, _, _| {},
        move |bounds, (), window, cx| {
            let reach = TINT_HEIGHT / bounds.size.height.max(px(1.));
            let faded = TINT * (1. - 1. / reach).max(0.);
            window.paint_quad(
                gpui::fill(
                    bounds,
                    linear_gradient(
                        180.,
                        linear_color_stop(color.opacity(TINT), 0.),
                        linear_color_stop(color.opacity(faded), reach.min(1.)),
                    ),
                )
                .corner_radii(radius)
                .corner_smoothing(cx.corner_smoothing()),
            );
        },
    )
    .absolute()
    .inset_0()
}

fn split(filled: f32, fill: Hsla, rest: Hsla) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(fill, filled),
        linear_color_stop(rest, filled),
    )
}

fn dots(filled: f32, phase: f32, color: Hsla) -> impl IntoElement {
    const THRESHOLDS: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let radius = bounds.size.height / 2.;
            let width = bounds.size.width * filled;
            let columns = (width / DOT).ceil() as usize;
            for row in 0..(bounds.size.height / DOT).ceil() as usize {
                let y = DOT * row as f32;
                let rise = (y + DOT / 2. - radius) / radius;
                let inset = radius * (1. - (1. - rise * rise).max(0.).sqrt());
                let end = width.min(bounds.size.width - inset);
                for column in 0..columns {
                    let x = DOT * column as f32;
                    let along = column as f32 / columns as f32;
                    let ripple = (along * 9. + row as f32 * 0.4 - phase).sin();
                    let density = 0.95 - 0.45 * along + 0.12 * ripple;
                    let threshold = (f32::from(THRESHOLDS[row % 4][column % 4]) + 0.5) / 16.;
                    let (left, right) = (x.max(inset), (x + DOT).min(end));
                    if threshold <= density && left < right {
                        window.paint_quad(gpui::fill(
                            Bounds::new(bounds.origin + point(left, y), size(right - left, DOT)),
                            color,
                        ));
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

pub(crate) fn text_width(
    text: &SharedString,
    font_size: Pixels,
    weight: FontWeight,
    window: &Window,
    cx: &App,
) -> Pixels {
    let run = TextRun {
        len: text.len(),
        font: gpui::Font {
            weight,
            ..gpui::font(system_font(cx))
        },
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text.clone(), font_size, &[run], None)
        .width()
        .ceil()
}

fn button(
    id: SharedString,
    label: SharedString,
    primary: bool,
    ghost: bool,
    colors: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .relative()
        .overflow_hidden()
        .h(BUTTON_HEIGHT)
        .min_w_0()
        .px(BUTTON_PADDING)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1()
        .rounded(radius::FULL)
        .text_xs()
        .line_height(px(16.))
        .font_weight(MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer()
        .text_color(if primary {
            colors.primary_foreground
        } else {
            colors.secondary_foreground
        })
        .when(!ghost, |button| button.a11y_button(label.clone()))
}

fn pressable(
    element: gpui::Stateful<gpui::Div>,
    toasts: &WeakEntity<Toasts>,
    press: Handler,
) -> gpui::Stateful<gpui::Div> {
    let (toasts, pressed) = (toasts.clone(), press.clone());
    element
        .on_click(move |click, window, cx| {
            if !toasts
                .read_with(cx, |this, _| this.strays(click))
                .unwrap_or(false)
            {
                cx.stop_propagation();
                press(window, cx);
            }
        })
        .on_a11y_action(gpui::AccessibleAction::Click, move |_, window, cx| {
            pressed(window, cx)
        })
}

fn card_radius() -> Pixels {
    BUTTON_HEIGHT / 2. + GAP + floating::BORDER
}

fn pill_radius() -> Pixels {
    CLOSE_SIZE / 2. + GAP + floating::BORDER
}

impl Toasts {
    fn shell(&self, item: &Item, depth: usize, peek: f32, colors: &Theme) -> AnyElement {
        let toast = &item.toast;
        let offset = STACK_OFFSET * depth as f32;
        let inset = (depth as f32 * STACK_SCALE_STEP).min(0.12) / 2.;
        let shell = div()
            .id(toast.element_id())
            .a11y_status_language(
                toast.message.clone(),
                toast.tone == Tone::Error,
                toast.locale,
            )
            .absolute()
            .top(px(peek - offset))
            .bottom(px(offset))
            .left(relative(inset))
            .right(relative(inset))
            .rounded(card_radius())
            .border(floating::BORDER)
            .border_color(colors.border)
            .bg(colors.popover)
            .child(tint(toast.tone, card_radius() - floating::BORDER, colors));
        if !item.fronted {
            return shell.into_any_element();
        }
        div()
            .id(toast.enter_id())
            .absolute()
            .inset_0()
            .child(shell)
            .into_any_element()
    }

    fn card(
        &self,
        item: &Item,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let reduce_motion = cx.reduce_motion();
        let toast = &item.toast;
        let id = toast.id.clone();
        let ghost = item.leaving.is_some();
        let layout_card = toast.description.is_some();
        let compact = self.compact(item);
        let squeezed = self.squeezed(item);
        let expanded = !compact && (squeezed || item.expanded || !item.has_details());
        let timer = item
            .remaining(now)
            .zip(toast.duration)
            .filter(|_| item.leaving.is_none());
        let has_actions = toast.action.is_some() || timer.is_some();
        let dismiss_button =
            toast.dismissible && (layout_card || has_actions || toast.dismiss_label.is_some());
        let corner_dismiss = toast.dismissible && !dismiss_button;
        let focus = self.notice_focus.clone().filter(|_| {
            !ghost
                && self
                    .front_notice()
                    .is_some_and(|front| front.toast.id == id)
        });
        let store = cx.entity().downgrade();
        let toggle: Handler = {
            let (store, id) = (store.clone(), id.clone());
            Rc::new(move |_, cx| {
                let _ = store.update(cx, |this, cx| this.toggle(&id, cx));
            })
        };
        let run = |handler: Option<Handler>, close: bool| -> Handler {
            let (store, id) = (store.clone(), id.clone());
            Rc::new(move |window, cx| {
                if let Some(handler) = &handler {
                    handler(window, cx);
                }
                if close {
                    let _ = store.update(cx, |this, cx| {
                        this.leave_notice(window, cx);
                        this.close(id.clone(), cx)
                    });
                }
            })
        };
        let left = |(remaining, total): (Duration, Duration)| {
            (remaining.as_secs_f32() / total.as_secs_f32().max(f32::EPSILON)).clamp(0., 1.)
        };
        let dismiss_text = toast
            .dismiss_label
            .unwrap_or_else(|| crate::i18n::t_resolved("Dismiss", cx));
        let room = window.viewport_size().width - EDGE * 2.;
        let room = self.room.get().map_or(room, |clear| room.min(clear));
        let mut primary = None;
        let mut dismiss = None;
        let mut primary_width = Pixels::ZERO;
        let mut dismiss_width = Pixels::ZERO;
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
                    let filled =
                        elapsed.as_secs_f32() / countdown.duration.as_secs_f32().max(f32::EPSILON);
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
            let filled = match counting {
                Some((_, filled)) => (!reduce_motion).then_some(filled),
                None if !dismiss_button => timer.map(left),
                None => None,
            };
            let fill = move |opacity: f32| -> Background {
                let fill = colors.primary.opacity(opacity);
                match filled {
                    Some(filled) => split(filled, fill, colors.muted_foreground),
                    None => fill.into(),
                }
            };
            primary_width = text_width(&label, px(12.), MEDIUM, window, cx) + BUTTON_PADDING * 2.;
            let button = button(
                format!("toast-action-{id}").into(),
                label.clone(),
                true,
                ghost,
                &colors,
            )
            .child(
                div()
                    .debug_selector(|| "toast-action-label".into())
                    .child(label),
            )
            .when(item.automatic(), |button| {
                button.debug_selector(|| "record-countdown".into())
            })
            .bg(fill(1.))
            .hover(move |style| style.bg(fill(0.8)))
            .when_some(locale.filter(|_| !ghost), |button, locale| {
                button.a11y_language(locale)
            });
            primary = Some(match action.press {
                Press::Run(handler) => button
                    .when(!ghost, |button| {
                        pressable(button, &store, run(Some(handler), toast.action_dismisses))
                    })
                    .when_some(focus.clone(), |button, [_, action]| {
                        button
                            .track_focus(&action)
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default()
                            })
                            .focus_visible(move |style| style.bg(fill(0.8)))
                    })
                    .into_any_element(),
                Press::Countdown(_) => {
                    let (countdown, id) = (store.clone(), id.clone());
                    button
                        .when(!ghost, |button| {
                            pressable(
                                button,
                                &store,
                                Rc::new(move |_, cx| {
                                    let _ = countdown
                                        .update(cx, |this, cx| this.press_countdown(&id, cx));
                                }),
                            )
                        })
                        .into_any_element()
                }
            });
        }
        if dismiss_button {
            let label = SharedString::from(dismiss_text.text);
            let seconds = timer.map(|(remaining, total)| {
                let digits = total.as_secs().max(1).to_string().len();
                let seconds = SharedString::from(remaining.as_millis().div_ceil(1_000).to_string());
                let width =
                    text_width(&seconds, px(12.), MEDIUM, window, cx).max(px(7. * digits as f32));
                (seconds, width)
            });
            dismiss_width = text_width(&label, px(12.), MEDIUM, window, cx)
                + BUTTON_PADDING * 2.
                + seconds
                    .as_ref()
                    .map_or(Pixels::ZERO, |(_, width)| px(4.) + *width);
            let rest = colors.secondary;
            let hovered = rest.blend(colors.foreground.opacity(0.05));
            let gauge = timer.map(left);
            let fill = move |rest: Hsla| -> Background {
                match gauge {
                    Some(gauge) => split(gauge, rest.blend(colors.foreground.opacity(0.08)), rest),
                    None => rest.into(),
                }
            };
            dismiss = Some(
                button(
                    format!("toast-dismiss-{id}").into(),
                    label.clone(),
                    false,
                    ghost,
                    &colors,
                )
                .bg(fill(rest))
                .hover(move |style| style.bg(fill(hovered)))
                .when_some(timer, |button, timer| {
                    let phase = if reduce_motion {
                        0.
                    } else {
                        timer.0.as_secs_f32() * -2.
                    };
                    button.child(dots(left(timer), phase, colors.foreground.opacity(0.15)))
                })
                .child(div().relative().child(label))
                .when(!ghost, |button| button.a11y_language(dismiss_text.locale))
                .when_some(seconds, |button, (seconds, width)| {
                    button.child(
                        div()
                            .relative()
                            .w(width)
                            .text_color(colors.muted_foreground)
                            .child(seconds),
                    )
                })
                .when(!item.automatic(), |button| {
                    button.debug_selector(|| "toast-dismiss".into())
                })
                .when(item.automatic() && !ghost, |button| {
                    let id = id.clone();
                    button.debug_selector(|| "cancel-countdown".into()).child(
                        gpui::canvas(
                            |bounds, window, _| {
                                window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)
                            },
                            move |_, hitbox, window, cx| {
                                window.defer(cx, move |window, cx| {
                                    if !hitbox.is_hovered_at(hitbox.bounds.center(), window) {
                                        self::dismiss(&id, cx);
                                    }
                                });
                            },
                        )
                        .absolute()
                        .inset_0(),
                    )
                })
                .when(!ghost, |button| {
                    pressable(button, &store, run(toast.on_dismiss.clone(), true))
                })
                .into_any_element(),
            );
        }
        let close = corner_dismiss.then(|| {
            div()
                .id(SharedString::from(format!("toast-close-{id}")))
                .size(CLOSE_SIZE)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(radius::FULL)
                .text_color(colors.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent))
                .debug_selector(|| "toast-dismiss".into())
                .when(!ghost, |close| {
                    close
                        .a11y_button(dismiss_text.text)
                        .a11y_language(dismiss_text.locale)
                        .tooltip(crate::ui::components::tooltip(dismiss_text.text))
                })
                .child(
                    svg()
                        .path("product/XIcon.svg")
                        .size(px(16.))
                        .text_color(colors.muted_foreground),
                )
                .when(!ghost, |button| {
                    pressable(button, &store, run(toast.on_dismiss.clone(), true))
                })
        });
        let title_width = (!toast.message.contains('\n'))
            .then(|| text_width(&toast.message, px(14.), FontWeight::SEMIBOLD, window, cx));
        let heading = |element: gpui::Stateful<gpui::Div>| {
            let (press, pressed) = (toggle.clone(), toggle.clone());
            element
                .a11y_button(toast.message.clone())
                .a11y_language(toast.locale)
                .aria_expanded(expanded)
                .when_some(focus.clone(), |element, [toggle, _]| {
                    element
                        .track_focus(&toggle)
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                        .focus_visible(move |style| style.bg(colors.accent))
                })
                .on_click(move |click, window, cx| {
                    if click.is_keyboard() {
                        press(window, cx);
                    }
                })
                .on_a11y_action(gpui::AccessibleAction::Click, move |_, window, cx| {
                    pressed(window, cx)
                })
        };
        let heading_id = SharedString::from(format!("toast-heading-{id}"));
        let message = div()
            .id(heading_id.clone())
            .when(squeezed && !compact && !ghost, heading)
            .min_w_0()
            .text_size(px(14.))
            .line_height(px(20.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(wrapped_text(toast.message.clone()));
        let frame = (INSET + floating::BORDER) + (GAP + floating::BORDER);
        let mut radius = card_radius();
        let body = if compact {
            radius = COMPACT / 2.;
            div().child(
                div()
                    .id(heading_id)
                    .when(!ghost, heading)
                    .rounded(radius::FULL)
                    .size(COMPACT - floating::BORDER * 2.)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .debug_selector(|| "toast-compact".into())
                    .child(
                        svg()
                            .path("product/TriangleAlertIcon.svg")
                            .size(px(18.))
                            .text_color(colors.foreground),
                    ),
            )
        } else if layout_card {
            let room_beside = GAP + primary_width;
            let widest = COLLAPSIBLE_WIDTH.min(room);
            let one_line = title_width
                .map(|title| frame + title + room_beside)
                .filter(|wanted| *wanted <= widest);
            let width = if primary.is_some() {
                one_line.map_or(widest, |wanted| wanted.max(WIDTH.min(room)))
            } else {
                WIDTH.min(room)
            };
            let beside_width = if primary.is_some() && (one_line.is_some() || !expanded) {
                room_beside
            } else {
                GAP
            };
            if !expanded {
                radius = pill_radius();
            }
            let (beside, below) = if expanded {
                (None, primary)
            } else {
                (primary, None)
            };
            div()
                .w(width - floating::BORDER * 2.)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .p(GAP)
                        .pl(INSET)
                        .cursor_pointer()
                        .child(message.flex_1().py(px(6.)))
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .justify_end()
                                .w(beside_width)
                                .children(beside),
                        ),
                )
                .when(expanded, |card| {
                    card.child(
                        div()
                            .mt(-GAP)
                            .px(INSET)
                            .pb(INSET)
                            .flex()
                            .flex_col()
                            .gap(GAP)
                            .children(toast.description.clone().map(|description| {
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .text_color(colors.muted_foreground)
                                    .child(wrapped_text(description))
                            }))
                            .when(below.is_some() || dismiss.is_some(), |details| {
                                details.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(GAP)
                                        .children(below)
                                        .children(dismiss),
                                )
                            }),
                    )
                })
        } else {
            let widths = [
                primary.is_some().then(|| GAP + primary_width),
                dismiss.is_some().then(|| GAP + dismiss_width),
                close.is_some().then_some(CLOSE_SIZE),
            ];
            let trailing = widths
                .into_iter()
                .flatten()
                .fold(Pixels::ZERO, |a, b| a + b);
            let width = WIDTH.min(room);
            if title_width.is_some_and(|title| frame + title + trailing <= width) {
                if close.is_some() {
                    radius = pill_radius();
                }
                div()
                    .flex()
                    .items_center()
                    .p(GAP)
                    .pl(INSET)
                    .whitespace_nowrap()
                    .child(message.flex_none().when(
                        primary.is_none() && dismiss.is_none() && close.is_none(),
                        |message| message.py(px(4.)).pr(GAP),
                    ))
                    .children(primary.map(|button| div().pl(GAP).child(button)))
                    .children(dismiss.map(|button| div().pl(GAP).child(button)))
                    .children(close)
            } else {
                div()
                    .w(width - floating::BORDER * 2.)
                    .px(INSET)
                    .pt(px(14.))
                    .pb(INSET)
                    .flex()
                    .flex_col()
                    .gap(GAP)
                    .child(message)
                    .when(trailing > Pixels::ZERO, |body| {
                        body.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(GAP)
                                .children(primary)
                                .children(dismiss)
                                .children(close.map(|close| close.ml(-GAP).my(px(-2.)))),
                        )
                    })
            }
        };
        let card = div()
            .id(toast.element_id())
            .when(!ghost, |card| {
                card.a11y_status_language(
                    toast.message.clone(),
                    toast.tone == Tone::Error,
                    toast.locale,
                )
                .when_some(toast.description.clone(), |card, text| {
                    card.aria_description(text)
                })
                .when(!squeezed && item.has_details(), |card| {
                    card.aria_expanded(expanded)
                })
                .when(compact, |card| {
                    card.tooltip(crate::ui::components::tooltip(toast.message.clone()))
                })
                .when(focus.is_some(), |card| {
                    card.on_key_down(cx.listener(Self::notice_key))
                })
            })
            .relative()
            .overflow_hidden()
            .rounded(radius)
            .border(floating::BORDER)
            .border_color(colors.border)
            .bg(colors.popover)
            .text_color(colors.popover_foreground)
            .shadow(toast_shadow(window))
            .when(!ghost && (squeezed || item.has_details()), |card| {
                pressable(card, &store, toggle)
            })
            .child(tint(toast.tone, radius - floating::BORDER, &colors))
            .child(div().relative().child(body));
        let wrapper = div().relative().flex().justify_end().child(card);
        if reduce_motion {
            return wrapper
                .id(toast.enter_id())
                .when(item.leaving.is_some(), |wrapper| wrapper.opacity(0.))
                .into_any_element();
        }
        match item.leaving.map(|left| now.saturating_duration_since(left)) {
            Some(elapsed) => {
                let start = (elapsed.as_secs_f32() / EXIT.as_secs_f32()).min(1.);
                let distance = f32::from(window.viewport_size().width);
                wrapper
                    .with_animation(
                        ElementId::Name(format!("toast-leave-{id}").into()),
                        Animation::new(EXIT.saturating_sub(elapsed).max(Duration::from_millis(1))),
                        move |wrapper, delta| {
                            let progress = start + (1. - start) * delta;
                            wrapper
                                .opacity(1. - progress)
                                .left(px(distance * progress * progress))
                        },
                    )
                    .into_any_element()
            }
            None => wrapper
                .with_animation(
                    ElementId::Name(toast.enter_id()),
                    Animation::new(ENTER).with_easing(ease_out_quint()),
                    |wrapper, delta| wrapper.opacity(delta).top(px(20. * (1. - delta))),
                )
                .into_any_element(),
        }
    }
}

fn toast_shadow(window: &Window) -> Vec<BoxShadow> {
    let alpha = if crate::ui::theme::is_dark(window) {
        [0.12, 0.12, 0.14, 0.16]
    } else {
        [0.03, 0.03, 0.04, 0.05]
    };
    [
        (1., 2., 0.),
        (4., 8., -2.),
        (12., 24., -6.),
        (24., 48., -12.),
    ]
    .into_iter()
    .zip(alpha)
    .map(|((y, blur, spread), alpha)| BoxShadow {
        color: gpui::black().opacity(alpha),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    })
    .collect()
}

impl Render for Toasts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        self.notice_focus
            .get_or_insert_with(|| [cx.focus_handle(), cx.focus_handle()]);
        if self.front_notice().is_none() {
            self.leave_notice(window, cx);
        }
        if let Some(item) = self
            .items
            .iter_mut()
            .rfind(|item| !self.covered.contains(&item.toast.id))
            && item.automatic()
            && item.leaving.is_none()
            && item.counting.is_none()
        {
            item.counting = Some(cx.background_executor().now());
            self.watch(cx);
        }
        let colors = theme(window);
        if self.items.iter().any(|item| {
            self.on_screen(item) && (item.deadline.is_some() || item.counting.is_some())
        }) {
            window.request_animation_frame();
        }
        let live = self.live();
        let visible = &live[live.len().saturating_sub(VISIBLE)..];
        let first = visible.iter().copied().min().unwrap_or(0);
        let count = visible.len();
        let stacked = count > 1 && !self.hovered;
        let peek = STACK_OFFSET * count.saturating_sub(1) as f32;
        let newest_live = live.last().copied();
        for &index in visible {
            self.items[index].fronted |= !stacked || newest_live == Some(index);
        }
        let overlays = (first..self.items.len())
            .filter(|&index| {
                self.items[index].leaving.is_some()
                    && newest_live.is_none_or(|newest| index > newest)
            })
            .collect::<Vec<_>>();
        let mut cards = if stacked {
            let front = visible[count - 1];
            let mut cards = visible[..count - 1]
                .iter()
                .enumerate()
                .map(|(position, &index)| {
                    self.shell(&self.items[index], count - 1 - position, peek, &colors)
                })
                .collect::<Vec<_>>();
            cards.push(self.card(&self.items[front], now, window, cx));
            cards
        } else {
            let mut shown = (first..self.items.len())
                .filter(|&index| {
                    visible.contains(&index)
                        || (self.items[index].leaving.is_some() && !overlays.contains(&index))
                })
                .collect::<Vec<_>>();
            self.sort(&mut shown);
            shown
                .into_iter()
                .map(|index| self.card(&self.items[index], now, window, cx))
                .collect()
        };
        cards.extend(overlays.into_iter().map(|index| {
            div()
                .absolute()
                .bottom_0()
                .right_0()
                .child(self.card(&self.items[index], now, window, cx))
                .into_any_element()
        }));
        let stack = (!cards.is_empty()).then(|| {
            div()
                .font_family(system_font(cx))
                .child(
                    div()
                        .id("toast-stack")
                        .relative()
                        .flex()
                        .flex_col()
                        .items_end()
                        .when(!stacked, |stack| stack.gap(GAP))
                        .when(stacked, |stack| stack.pt(px(peek)))
                        .capture_any_mouse_down(cx.listener(
                            |this, press: &MouseDownEvent, _, cx| {
                                let now = cx.background_executor().now();
                                this.early.set(
                                    this.still_at(&this.rested, press.position, SETTLE, now)
                                        || this.still_at(
                                            &this.pointer,
                                            press.position,
                                            REACTION,
                                            now,
                                        ),
                                );
                            },
                        ))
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
                .into_any_element()
        });
        let toasts = cx.entity();
        let watched = toasts.clone();
        canvas(
            move |bounds, window, cx| {
                let window_id = window.window_handle().window_id();
                let pointer = &toasts.read(cx).pointer;
                pointer.set(pointer.get().or(Some(window.mouse_position())));
                let kept = cx
                    .global::<KeptClear>()
                    .0
                    .borrow_mut()
                    .remove(&window_id)
                    .unwrap_or_default();
                let [beside, past_field_start, past_controls] = kept.room(bounds);
                let covered = cx
                    .global::<Covered>()
                    .0
                    .borrow_mut()
                    .remove(&window_id)
                    .unwrap_or_default();
                let tight = kept.draft.is_some() && beside.is_none();
                let inset =
                    kept.draft
                        .filter(|_| {
                            toasts.read(cx).items.iter().any(|item| {
                                item.leaving.is_none() && toasts.read(cx).squeezed(item)
                            })
                        })
                        .map(|draft| {
                            let right = kept.resting_right(bounds, size(COMPACT, COMPACT));
                            draft.right() - (right - COMPACT)
                        })
                        .filter(|inset| *inset > Pixels::ZERO)
                        .unwrap_or_default();
                if draft_inset(window, cx) != inset {
                    cx.global::<DraftInset>()
                        .0
                        .borrow_mut()
                        .insert(window_id, inset);
                    cx.defer(|cx| cx.refresh_windows());
                }
                if toasts.read(cx).tight != tight {
                    let toasts = toasts.clone();
                    cx.defer(move |cx| {
                        toasts.update(cx, |toasts, cx| {
                            toasts.tighten(tight, Instant::now());
                            toasts.watch(cx);
                            cx.notify();
                        })
                    });
                }
                let hint = cx.global::<Hints>().0.borrow_mut().remove(&window_id);
                if toasts.read(cx).hint.as_ref() != hint.as_ref().map(Toast::id_ref) {
                    let toasts = toasts.clone();
                    cx.defer(move |cx| {
                        if let Some(shown) = toasts.update(cx, |toasts, _| {
                            std::mem::replace(
                                &mut toasts.hint,
                                hint.as_ref().map(|hint| hint.id.clone()),
                            )
                        }) {
                            toasts.update(cx, |toasts, cx| toasts.close(shown, cx));
                        }
                        if let Some(hint) = hint {
                            show_in(&toasts, hint, cx);
                        }
                    });
                }
                if toasts.read(cx).covered != covered {
                    let toasts = toasts.clone();
                    cx.defer(move |cx| {
                        toasts.update(cx, |toasts, cx| {
                            toasts.cover(covered, Instant::now());
                            toasts.watch(cx);
                            cx.notify();
                        })
                    });
                }
                let room = beside
                    .or(past_field_start)
                    .or(past_controls)
                    .filter(|_| kept.draft.is_none() || !toasts.read(cx).pinned())
                    .filter(|room| *room < bounds.size.width - EDGE * 2.);
                if toasts.read(cx).room.replace(room) != room && stack.is_some() {
                    toasts.read(cx).moved.set(None);
                    let toasts = toasts.clone();
                    cx.defer(move |cx| toasts.update(cx, |_, cx| cx.notify()));
                }
                if stack.is_none() && toasts.read(cx).hovered {
                    let toasts = toasts.clone();
                    cx.defer(move |cx| {
                        toasts.update(cx, |toasts, cx| {
                            toasts.hover(false, Instant::now());
                            toasts.watch(cx);
                            cx.notify();
                        })
                    });
                }
                stack.map(|mut stack| {
                    let size = stack.layout_as_root(gpui::AvailableSpace::min_size(), window, cx);
                    let state = toasts.read(cx);
                    let right = state
                        .right
                        .get()
                        .filter(|_| state.hovered && state.pointer.get() != state.rested.get())
                        .unwrap_or_else(|| {
                            if state.pinned() {
                                bounds.right() - EDGE
                            } else {
                                kept.resting_right(bounds, size)
                            }
                        })
                        .max(bounds.left() + EDGE + size.width)
                        .min(bounds.right() - EDGE);
                    let last = state.right.replace(Some(right));
                    if state.moved.get().is_none()
                        || last.is_none_or(|last| (last - right).abs() > px(1.))
                    {
                        state.moved.set(Some(cx.background_executor().now()));
                        state.rested.set(state.pointer.get());
                        let toasts = toasts.clone();
                        cx.defer(move |cx| {
                            toasts.update(cx, |toasts, cx| {
                                toasts.settling = Some(cx.spawn(async move |this, cx| {
                                    cx.background_executor().timer(SETTLE).await;
                                    let _ = this.update(cx, |this, cx| {
                                        this.settling = None;
                                        cx.notify();
                                    });
                                }));
                            })
                        });
                    }
                    let origin =
                        point(right, bounds.bottom() - EDGE) - point(size.width, size.height);
                    let area = Bounds::new(origin, size);
                    if !toasts
                        .read(cx)
                        .landed_under(area, cx.background_executor().now())
                    {
                        window.insert_hitbox(area, HitboxBehavior::BlockMouse);
                    }
                    stack.prepaint_at(origin, window, cx);
                    stack
                })
            },
            move |_, stack, window, cx| {
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        watched.update(cx, |this, cx| {
                            this.point(event.position, Instant::now());
                            if this.settling.is_some() {
                                cx.notify();
                            }
                        });
                    }
                });
                if let Some(mut stack) = stack {
                    stack.paint(window, cx);
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

fn clear_spans(
    area: Bounds<Pixels>,
    height: Pixels,
    controls: &[Bounds<Pixels>],
) -> Vec<(Pixels, Pixels)> {
    let bottom = area.bottom() - EDGE;
    controls
        .iter()
        .filter(|control| control.top() < bottom && control.bottom() > bottom - height)
        .fold(
            vec![(area.left() + EDGE, area.right() - EDGE)],
            |spans, control| {
                spans
                    .into_iter()
                    .flat_map(|(left, right)| {
                        [
                            (left, right.min(control.left() - GAP / 2.)),
                            (left.max(control.right() + GAP / 2.), right),
                        ]
                    })
                    .filter(|(left, right)| left < right)
                    .collect()
            },
        )
}

impl Kept {
    fn obstacles(&self, area: Bounds<Pixels>) -> [Vec<Bounds<Pixels>>; 3] {
        let up_to_fields = self.fields.iter().map(|field| {
            Bounds::from_corners(point(area.left(), field.top()), field.bottom_right())
        });
        let field_starts = self.fields.iter().map(|field| {
            let width = field.size.width.min(FIELD_START);
            Bounds::new(field.origin, gpui::size(width, field.size.height))
        });
        [
            self.controls
                .iter()
                .chain(&self.draft)
                .copied()
                .chain(up_to_fields)
                .collect(),
            self.controls.iter().copied().chain(field_starts).collect(),
            self.controls.clone(),
        ]
    }

    fn room(&self, area: Bounds<Pixels>) -> [Option<Pixels>; 3] {
        self.obstacles(area).map(|obstacles| {
            clear_spans(area, TALL, &obstacles)
                .into_iter()
                .map(|(left, right)| right - left)
                .rfind(|room| *room >= MIN_WIDTH)
        })
    }

    fn resting_right(&self, area: Bounds<Pixels>, size: Size<Pixels>) -> Pixels {
        let corner = self
            .side_panel
            .map(|panel| panel.left())
            .filter(|left| *left >= area.left() + EDGE * 2. + size.width)
            .unwrap_or(area.right())
            - EDGE;
        let [everything, field_starts, controls] = self.obstacles(area);
        [
            (size.height, everything),
            (size.height, field_starts),
            (size.height, controls.clone()),
            (PILL_HEIGHT, controls),
        ]
        .into_iter()
        .find_map(|(height, obstacles)| {
            clear_spans(area, height, &obstacles)
                .into_iter()
                .filter(|(left, right)| *right - *left >= size.width)
                .map(|(left, right)| corner.max(left + size.width).min(right))
                .min_by(|a, b| {
                    f32::from((*a - corner).abs()).total_cmp(&f32::from((*b - corner).abs()))
                })
        })
        .unwrap_or(area.right() - EDGE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ToastHost {
        toasts: Entity<Toasts>,
    }

    impl Render for ToastHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.toasts.clone())
        }
    }

    fn store() -> Toasts {
        Toasts {
            items: Vec::new(),
            hovered: false,
            hidden: false,
            covered: HashSet::new(),
            hint: None,
            ticker: None,
            tight: false,
            notice_focus: None,
            return_focus: None,
            room: Cell::new(None),
            right: Cell::new(None),
            moved: Cell::new(None),
            early: Cell::new(false),
            pointer: Cell::new(None),
            rested: Cell::new(None),
            parked: false,
            settling: None,
        }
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
    fn closing_the_last_toast_on_screen_restarts_the_timers_beside_a_covered_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let start = cx.executor().now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut toasts = store();
        toasts.insert(Toast::warning("Transcription stopped").id("retry"), start);
        toasts.insert(Toast::info("Saved").id("saved"), start);
        toasts.cover(HashSet::from(["retry".into()]), start);
        toasts.hover(true, at(1));
        assert!(toasts.dismiss("saved", at(1)));
        toasts.expire(at(2));
        toasts.insert(Toast::info("Copied").id("copied"), at(2));
        toasts.expire(at(7));
        assert!(!toasts.showing("copied"));
        assert!(!toasts.showing("retry"));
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

    #[test]
    fn a_sticky_warning_follows_the_language_until_its_id_is_reused() {
        use crate::{i18n::t_static, meeting::schedule::capture};
        use gpui::Role;

        const ID: &str = "warning";
        let window = crate::ui::a11y::TestA11yWindow::open(
            size(px(800.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            |_, cx| ToastHost {
                toasts: install(cx),
            },
        );
        let assert_shows = |locale, message| {
            window.set_locale(locale);
            let tree = window.draw_tree();
            let warnings = tree.root().items(Role::Status);
            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].label(), t_static(locale, message));
            assert_eq!(warnings[0].raw().language(), Some(locale));
            let dismiss = tree.find(Role::Button, t_static(locale, "Dismiss"));
            assert_eq!(dismiss.effective_language(), Some(locale));
            assert_eq!(window.update_view(|_, _, cx| time_left(ID, cx)), None);
        };

        window.update_view(|_, _, cx| sticky_warning(ID, capture::SCREEN_PERMISSION, cx));
        for locale in ["fr", "hu", "tr", "en"] {
            assert_shows(locale, capture::SCREEN_PERMISSION);
        }
        window.update_view(|_, _, cx| {
            dismiss(ID, cx);
            sticky_warning(ID, capture::DISCLOSURE_FAILED, cx);
        });
        assert_shows("fr", capture::DISCLOSURE_FAILED);

        window.update_view(|_, _, cx| {
            dismiss(ID, cx);
            show(Toast::warning("Another warning").id(ID), cx);
        });
        window.set_locale("tr");
        assert_eq!(
            window.update_view(|_, _, cx| message(ID, cx)).as_deref(),
            Some("Another warning")
        );
    }

    #[gpui::test]
    fn an_error_raised_in_a_note_window_shows_in_that_window(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext;

        cx.update(crate::ui::theme::UiFonts::init);
        let main = cx.update(install);
        let note_window = cx.add_window_view(|_, _| store()).1.window_handle();
        let other_window = cx.add_window_view(|_, _| store()).1.window_handle();
        let note_stack = cx.update(|cx| window_stack(note_window, cx));

        let error = |message: &'static str| Toast::error(message).id(message);
        cx.update(|cx| show_for(note_window, error("Could not update this setting."), cx));
        cx.update(|cx| show_for(other_window, error("Could not start sign-in."), cx));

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

    #[gpui::test]
    fn a_countdown_starts_under_a_newer_toast_that_is_leaving(cx: &mut gpui::TestAppContext) {
        let start = cx.executor().now();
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
            start,
        );
        toasts.insert(Toast::info("Saved").id("saved"), start);
        assert!(toasts.dismiss("saved", start));
        assert!(toasts.toggle_countdown("update", start));
        assert_eq!(toasts.expire(start + Duration::from_secs(3)).len(), 1);
    }

    #[test]
    fn a_toast_announces_a_translation_only_when_its_whole_message_is_translated() {
        use anlg_camera_watermark_core::{CameraApp, CameraGuidance, CameraGuidanceKind};
        use gpui::{Role, size};

        use crate::i18n::LocalizedText;
        use crate::meeting::{camera, live::join_sentences};

        let window = crate::ui::a11y::TestA11yWindow::open(
            size(px(800.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::default()),
            |_, cx| ToastHost {
                toasts: install(cx),
            },
        );
        let announced = |role, text: &str| {
            let tree = window.draw_tree();
            tree.find(role, text).raw().language().map(str::to_owned)
        };

        let guidance = CameraGuidance {
            session_id: "s1".into(),
            kind: CameraGuidanceKind::PickCamera,
            app: CameraApp::Zoom,
        };
        for locale in ["ru", "ko"] {
            window.set_locale(locale);
            window.update_view(|_, _, cx| camera::show_guidance_toast(&guidance, cx));
            let (text, language) = camera::guidance_message_for_locale(&guidance, locale);
            assert_eq!(announced(Role::Status, &text).as_deref(), Some(language));
        }
        assert_eq!(camera::guidance_message_for_locale(&guidance, "ru").1, "ru");

        let korean = LocalizedText {
            text: "합성 문장.",
            locale: "ko",
        };
        let english = LocalizedText::english("Synthetic sentence.");
        for (first, second, language) in [
            (korean, korean, "ko"),
            (korean, english, "en"),
            (english, korean, "en"),
        ] {
            let notice = join_sentences(first, second);
            window.update_view(|_, _, cx| localized_info(notice.clone(), cx));
            assert_eq!(
                announced(Role::Status, &notice.0).as_deref(),
                Some(language)
            );
        }
    }

    #[test]
    fn interrupted_recovery_toast_only_exposes_discard_action_and_closes_when_activated() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        use gpui::{Role, size};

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
        window.update_view(|host, _, cx| {
            host.toasts.update(cx, |toasts, cx| {
                toasts.items[0].expanded = false;
                cx.notify();
            })
        });
        let discard = window.draw_tree().find(Role::Button, "Discard").id;
        assert!(window.draw_tree().find(Role::Button, "Discard").clickable());

        window.press(discard);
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

    #[gpui::test]
    fn a_pinned_toast_times_out_under_a_parked_pointer_but_waits_for_one_that_moves_in(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::ui::theme::UiFonts::init);
        cx.update(|cx| cx.set_global(crate::i18n::LocaleState::default()));
        let (host, cx) = cx.add_window_view(|_, cx| ToastHost {
            toasts: install(cx),
        });
        let corner = cx.update(|window, _| {
            let size = window.viewport_size();
            point(size.width - EDGE * 3., size.height - EDGE * 2.)
        });
        let nudge = point(GAP / 2., px(0.));
        let settle = |at, cx: &mut gpui::VisualTestContext| {
            cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
            cx.executor().advance_clock(SETTLE * 2);
            cx.run_until_parked();
        };
        let runs = |cx: &mut gpui::VisualTestContext| {
            host.read_with(cx, |host, cx| {
                let toasts = host.toasts.read(cx);
                assert!(toasts.hovered);
                let front = toasts.items.last().unwrap();
                front.deadline.is_some()
            })
        };
        let finish = |cx: &mut gpui::VisualTestContext| {
            let toasts = host.read_with(cx, |host, _| host.toasts.clone());
            toasts.update(cx, |toasts, cx| {
                let front = toasts.items.last().unwrap();
                let end = front.leaving.or(front.deadline).unwrap();
                toasts.expire(end);
                toasts.expire(end + EXIT);
                cx.notify();
                toasts.items.len()
            })
        };
        let notice = || {
            Toast::info("Updated to Anarlog 2.0.14")
                .id("notice")
                .duration(Duration::from_secs(600))
                .pinned()
        };
        let other = || {
            Toast::info("Joined the team")
                .id("other")
                .duration(Duration::from_secs(600))
        };
        let away = point(px(8.), px(8.));

        settle(corner, cx);
        cx.update(|_, cx| show(notice(), cx));
        settle(corner, cx);
        settle(corner + nudge, cx);
        assert!(runs(cx), "a parked pointer");

        cx.update(|_, cx| show(other(), cx));
        settle(corner, cx);
        assert!(!runs(cx), "another toast waits");
        cx.update(|_, cx| dismiss("other", cx));
        assert_eq!(finish(cx), 1);
        assert!(runs(cx), "the notice alone again");
        assert_eq!(finish(cx), 0, "the notice closes");

        settle(away, cx);
        cx.update(|_, cx| show(notice(), cx));
        settle(away, cx);
        settle(corner, cx);
        assert!(!runs(cx), "a pointer entering the notice");
        cx.update(|_, cx| dismiss("notice", cx));
        cx.update(|_, cx| show(notice().id("next"), cx));
        settle(corner, cx);
        assert!(runs(cx), "a notice replacing a hovered one");
        settle(corner - point(EDGE, px(0.)), cx);
        assert!(!runs(cx), "a pointer moving on the notice");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_right_to_left_title_shows_every_word_in_a_narrow_toast() {
        const TITLE: &str = "عنوان تجريبي طويل يحتاج إلى أكثر من سطر واحد داخل إشعار ضيق.";
        for description in [None, Some("وصف تجريبي.")] {
            crate::ui::wrapped_text::tests::assert_drawn_whole(
                TITLE,
                |cx| gpui::Font {
                    weight: FontWeight::SEMIBOLD,
                    ..gpui::font(system_font(cx))
                },
                move |_, cx| {
                    let toasts = stack(cx);
                    let mut toast = Toast::error(TITLE);
                    toast.description = description.map(Into::into);
                    show_in(&toasts, toast, cx);
                    toasts.into_any_element()
                },
            );
        }
    }
}
