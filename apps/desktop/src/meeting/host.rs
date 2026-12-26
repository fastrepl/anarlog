use desktop_runtime::{Result, ServiceError, SessionId};
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{
    App, AppContext, Bounds, DisplayId, Entity, Pixels, Point, Subscription,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, point, px,
};
use tokio::sync::oneshot;

use super::MeetingServices;
use super::floating::{FloatingBar, FloatingEvent, Surface, shows_expand, transcript_allowed};
use super::live::{LiveState, SessionMode};
use super::playback;

pub type Reply<T = ()> = oneshot::Receiver<Result<T>>;

struct SavedFloating {
    session: SessionId,
    display_id: Option<DisplayId>,
    stop: Point<Pixels>,
    expanded: bool,
    surface: Surface,
}

pub fn start(services: &MeetingServices, session: SessionId) -> Result<Reply> {
    services.playback.send(playback::Command::Pause)?;
    services.capture.start(session)
}

pub fn stop(services: &MeetingServices) -> Result<Reply> {
    services.capture.stop()
}

pub fn stop_session(services: &MeetingServices, id: &SessionId) -> BoxFuture<'static, Result<()>> {
    let capture = &services.capture;
    match capture.active_capture() {
        Some(active) if active.session_id == *id.0 => {
            acknowledged(capture.stop_capture(active)).boxed()
        }
        _ => async { Ok(()) }.boxed(),
    }
}

pub async fn acknowledged<T>(reply: Result<Reply<T>>) -> Result<()> {
    reply?.await.unwrap_or(Err(ServiceError::Closed)).map(drop)
}

pub struct MeetingHost {
    live: Entity<LiveState>,
    recording: Option<SessionId>,
    floating: Option<(WindowHandle<FloatingBar>, Subscription)>,
    saved_floating: Option<SavedFloating>,
}

impl MeetingHost {
    pub fn install(cx: &mut App) -> Self {
        Self {
            live: LiveState::install(cx),
            recording: None,
            floating: None,
            saved_floating: None,
        }
    }

    pub fn live(&self) -> &Entity<LiveState> {
        &self.live
    }

    pub fn recording_changes(&mut self, cx: &App) -> Vec<(SessionId, bool)> {
        let current = self
            .live
            .read(cx)
            .current()
            .filter(|live| live.live())
            .map(|live| live.session.clone());
        if current == self.recording {
            return Vec::new();
        }
        let mut changes = Vec::new();
        if let Some(previous) = self.recording.take() {
            changes.push((previous, false));
        }
        if let Some(current) = &current {
            changes.push((current.clone(), true));
        }
        self.recording = current;
        changes
    }

    pub fn show_floating(&self, cx: &mut App) {
        if let Some((handle, _)) = &self.floating {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
    }

    pub fn floating_open(&self) -> bool {
        self.floating.is_some()
    }

    #[cfg(test)]
    pub(crate) fn floating_expanded(&self, cx: &App) -> Option<bool> {
        self.floating
            .as_ref()
            .and_then(|(handle, _)| handle.read_with(cx, |bar, _| bar.expanded()).ok())
    }

    #[cfg(test)]
    pub(crate) fn floating_bounds(&self, cx: &mut App) -> Option<Bounds<Pixels>> {
        self.floating
            .as_ref()
            .and_then(|(handle, _)| handle.update(cx, |_, window, _| window.bounds()).ok())
    }

    #[cfg(test)]
    pub(crate) fn floating_display_id(&self, cx: &mut App) -> Option<DisplayId> {
        self.floating.as_ref().and_then(|(handle, _)| {
            handle
                .update(cx, |_, window, cx| window.display(cx).map(|d| d.id()))
                .ok()
                .flatten()
        })
    }

    #[cfg(test)]
    pub(crate) fn save_floating_for_test(
        &mut self,
        session: SessionId,
        display_id: Option<DisplayId>,
        origin: Point<Pixels>,
        expanded: bool,
    ) {
        let surface = Surface::new(expanded, true, 1.);
        self.saved_floating = Some(SavedFloating {
            session,
            display_id,
            stop: origin + surface.stop_in_window(),
            expanded,
            surface,
        });
    }

    #[cfg(test)]
    pub(crate) fn set_floating_expanded(&self, expanded: bool, cx: &mut App) {
        if let Some((handle, _)) = &self.floating {
            let _ = handle.update(cx, |bar, _, cx| bar.set_expanded(expanded, cx));
        }
    }

    pub fn sync_floating(
        &mut self,
        enabled: bool,
        services: Option<&MeetingServices>,
        cx: &mut App,
    ) -> Result<()> {
        let live = self
            .live
            .read(cx)
            .current()
            .filter(|live| live.mode == SessionMode::Active)
            .cloned();
        if self.saved_floating.as_ref().is_some_and(|saved| {
            live.as_ref()
                .is_none_or(|live| live.session != saved.session)
        }) {
            self.saved_floating = None;
        }
        let target = if enabled && services.is_some() {
            live.as_ref()
        } else {
            None
        };
        match (&self.floating, target, services) {
            (None, Some(live), Some(services)) => {
                let saved = self
                    .saved_floating
                    .take()
                    .filter(|saved| saved.session == live.session);
                let expanded =
                    saved.as_ref().is_some_and(|saved| saved.expanded) && shows_expand(live);
                let allowed = transcript_allowed(live, cx);
                let surface = saved
                    .as_ref()
                    .map(|saved| saved.surface)
                    .filter(|surface| expanded && allowed && surface.fits(cx))
                    .unwrap_or_else(|| Surface::for_app(false, allowed, cx));
                let zoom = crate::zoom::factor(cx);
                let size = crate::zoom::window_size(surface.window_size(), cx);
                let saved_placement = saved.filter(|saved| {
                    saved
                        .display_id
                        .is_none_or(|id| cx.find_display(id).is_some())
                });
                let (bounds, display_id) = match saved_placement {
                    Some(saved) => {
                        let work_area = if saved.surface.fits(cx) {
                            None
                        } else {
                            saved
                                .display_id
                                .and_then(|id| cx.find_display(id))
                                .or_else(|| cx.primary_display())
                                .map(|display| display.visible_bounds())
                        };
                        let origin = surface.window_origin(saved.stop, work_area);
                        (Bounds::new(origin, size), saved.display_id)
                    }
                    None => {
                        let primary = cx.primary_display();
                        let compact = crate::zoom::window_size(surface.size(), cx);
                        let bounds = match &primary {
                            Some(display) => {
                                let visible = display.visible_bounds();
                                Bounds::new(
                                    point(
                                        visible.center().x - compact.width / 2.,
                                        visible.bottom() - compact.height - px(8.),
                                    ) - surface.origin().map(|length| length * zoom),
                                    size,
                                )
                            }
                            None => Bounds::centered(None, size, cx),
                        };
                        (bounds, primary.map(|display| display.id()))
                    }
                };
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    display_id,
                    titlebar: None,
                    focus: false,
                    show: !cfg!(target_os = "macos"),
                    kind: WindowKind::PopUp,
                    is_movable: true,
                    is_resizable: false,
                    is_minimizable: false,
                    window_background: WindowBackgroundAppearance::Transparent,
                    app_id: crate::platform::package::window_app_id(),
                    ..Default::default()
                };
                let state = self.live.clone();
                let services = services.clone();
                let mut subscription = None;
                let handle = cx
                    .open_window(options, |window, cx| {
                        crate::platform::windows::configure_floating_panel(window);
                        window
                            .observe_window_appearance(|window, _| window.refresh())
                            .detach();
                        let bar = cx.new(|cx| FloatingBar::new(state, cx));
                        bar.update(cx, |bar, cx| bar.restore(surface, cx));
                        if expanded {
                            bar.update(cx, |bar, cx| bar.set_expanded(true, cx));
                        }
                        subscription = Some(cx.subscribe(&bar, move |_, event, cx| {
                            let FloatingEvent::Stop = event;
                            let reply = stop(&services);
                            cx.background_executor()
                                .spawn(async move {
                                    if let Err(error) = acknowledged(reply).await {
                                        tracing::error!(%error, "floating bar stop failed");
                                    }
                                })
                                .detach();
                        }));
                        bar
                    })
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                if let Some(subscription) = subscription {
                    self.floating = Some((handle, subscription));
                }
            }
            (Some(_), None, _) => {
                if let Some((handle, _)) = self.floating.take() {
                    let saved = handle
                        .update(cx, |bar, window, cx| {
                            let display_id = window.display(cx).map(|display| display.id());
                            let surface = bar.surface();
                            let stop = surface
                                .stop_in_window()
                                .map(|length| length * crate::zoom::factor(cx))
                                + window.bounds().origin;
                            let expanded = bar.expanded();
                            window.remove_window();
                            (display_id, stop, expanded, surface)
                        })
                        .ok();
                    if let (Some(live), Some((display_id, stop, expanded, surface))) =
                        (live.as_ref(), saved)
                    {
                        self.saved_floating = Some(SavedFloating {
                            session: live.session.clone(),
                            display_id,
                            stop,
                            expanded,
                            surface,
                        });
                    } else {
                        self.saved_floating = None;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
