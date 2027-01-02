mod account_refresh;
pub(crate) mod attachment_sync;
mod automation;
pub(crate) mod chrome;
mod cloud_api;
mod device_approval;
mod enterprise_capture;
pub mod instruction;
pub(crate) mod lifecycle;
pub mod lock;
mod meeting_schedule;
mod note_windows;
mod notifications;
mod recording_reminder;
mod release_notes;
mod shared_notes;
mod startup;
pub use startup::saved_language;
pub mod team_invitations;
pub mod toasts;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use desktop_runtime::{DocumentSnapshot, Reply, RuntimeHandle, ServiceError, SessionId};
use futures::{StreamExt, future::BoxFuture};
use gpui::{AppContext, Context, Entity, Focusable, Render, Subscription, Window, div, prelude::*};

use crate::{
    application_services::{Effects, HostCommand, NativeServices},
    contracts::{
        EditorEvent, EditorInit, LaneContext, MeetingIntent, ProductEvent, ProductRoute,
        WorkspaceEvent,
    },
    editor::{EditorPane, EditorReadOnlyReason, menu::EditorRequest},
    meeting::{
        MeetingServices,
        capture::{CaptureEvent, CaptureService, Phase},
        host::{self, MeetingHost},
        playback::{self, Playback},
        recovery, retention,
    },
    product::{
        OpenContact, OpenWorkspaceSection, ProductPane,
        cloud::{auth::SecureAuthProvider, host::NativeHost},
        local::HostEffects,
    },
    runtime_bridge,
    ui::theme::theme,
    workspace::{
        NoteEvent, RECORDING_MISSED, WorkspaceAction, WorkspaceView, navigation::Route, pins,
    },
};

struct ProfileStorage {
    root: PathBuf,
    vault: PathBuf,
}

impl anlg_storage::StorageRuntime for ProfileStorage {
    fn global_base(&self) -> Result<PathBuf, anlg_storage::Error> {
        Ok(self.root.clone())
    }

    fn vault_base(&self) -> Result<PathBuf, anlg_storage::Error> {
        Ok(self.vault.clone())
    }
}

const NATIVE_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

const TITLE_UNSAVED_AT_QUIT: &str =
    "Save or restore the title and finish pending work before quitting.";
pub(crate) const STARTUP_FAILED_TOAST: &str = "native-startup-failed";
const PINS_FAILED_TOAST: &str = "pinned-tabs-failed";
const LOCKED_BEFORE_RECORDING: &str =
    "Anarlog locked before recording started. Press Record again.";

#[cfg(any(test, debug_assertions))]
pub struct HeldStartup(
    pub std::sync::Mutex<Option<futures::channel::oneshot::Receiver<Result<(), ServiceError>>>>,
);

#[cfg(any(test, debug_assertions))]
impl gpui::Global for HeldStartup {}

#[cfg(debug_assertions)]
pub struct DesktopDecorations(pub gpui::Decorations, pub gpui::WindowButtonLayout);

#[cfg(debug_assertions)]
impl gpui::Global for DesktopDecorations {}

struct PendingProduct {
    route: ProductRoute,
    workspace_route: Route,
    settings_section: Option<String>,
}

pub struct ApplicationView {
    runtime: RuntimeHandle,
    window: gpui::AnyWindowHandle,
    focus: gpui::FocusHandle,
    restore_focus: Option<gpui::FocusHandle>,
    pre_gate_focus: Option<gpui::FocusHandle>,
    gate_active: bool,
    #[cfg(test)]
    force_window_chrome: bool,
    notifications: notifications::Notifications,
    schedule: meeting_schedule::MeetingSchedule,
    preferences_task: Option<gpui::Task<()>>,
    chrome: chrome::Chrome,
    workspace: Entity<WorkspaceView>,
    editor: Option<Entity<EditorPane>>,
    meeting_host: MeetingHost,
    welcome_demo: Option<(SessionId, desktop_runtime::CancellationToken)>,
    main_window_active: bool,
    pending_floating_bar: Option<gpui::Task<()>>,
    pending_starts: Vec<(SessionId, bool)>,
    floating_pinned_session: Option<SessionId>,
    automation: Entity<crate::meeting::automation::MeetingAutomation>,
    recording_reminder: recording_reminder::Reminder,
    dictation: Option<Entity<crate::dictation::Dictation>>,
    _recording_shortcut: Entity<crate::recording_shortcut::RecordingShortcut>,
    product: Option<Entity<ProductPane>>,
    pending_product: Option<PendingProduct>,
    startup_error: Option<String>,
    trial_dialogs: Entity<crate::product::trial::TrialDialogs>,
    device_approval: Entity<crate::product::cloud::device_approval_view::DeviceApproval>,
    instruction: Entity<instruction::Instruction>,
    services: Option<MeetingServices>,
    native: Option<NativeServices>,
    storage_channel: Option<anlg_desktop_identity::Channel>,
    storage_root: PathBuf,
    editor_vault: PathBuf,
    writers_paused: bool,
    activities_frozen: Option<retention::Freeze>,
    #[cfg(test)]
    host_effects: Arc<Effects>,
    background_cancel: desktop_runtime::CancellationToken,
    lifecycle: lifecycle::Lifecycle,
    toasts: Entity<toasts::Toasts>,
    capture_notice: Option<(SessionId, bool)>,
    closing: bool,
    drain_timed_out: bool,
    drained: bool,
    subscriptions: Vec<Subscription>,
    editor_subscriptions: Vec<Subscription>,
    product_subscriptions: Vec<Subscription>,
    pins_revision: Option<pins::Revision>,
    pins_saving: bool,
    pins_pending: Option<Arc<[Route]>>,
    note_windows:
        std::collections::HashMap<SessionId, gpui::WindowHandle<crate::note_window::NoteWindow>>,
    note_subscriptions: std::collections::HashMap<SessionId, Vec<Subscription>>,
}

impl ApplicationView {
    pub fn native_ready(&self) -> bool {
        self.native.is_some()
    }

    pub fn workspace(&self) -> &Entity<WorkspaceView> {
        &self.workspace
    }

    pub fn trial_dialogs(&self) -> &Entity<crate::product::trial::TrialDialogs> {
        &self.trial_dialogs
    }

    pub(super) fn background_cancel(&self) -> desktop_runtime::CancellationToken {
        self.background_cancel.child_token()
    }

    pub fn new(
        runtime: RuntimeHandle,
        ready: Reply<()>,
        storage: crate::launch::Storage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let storage_channel = storage.channel;
        let storage_root = storage.root.clone();
        let profile = storage.root.clone();
        let shipping_store = storage.shipping_store();
        let shipping_webview = storage.shipping_webview();
        let trial_mirror = storage.shipping_webview();
        cx.set_global(crate::shipping_store::ShippingStore(shipping_store.clone()));
        let meeting_host = MeetingHost::install(cx);
        let toasts = toasts::install(cx);
        let device_approval = crate::product::cloud::device_approval_view::install(cx);
        let live = meeting_host.live().clone();
        let automation = cx.new(|cx| {
            crate::meeting::automation::MeetingAutomation::new(
                runtime.clone(),
                Some(profile.clone()),
                window,
                cx,
            )
        });
        let workspace = cx.new(|cx| {
            WorkspaceView::new(
                LaneContext {
                    runtime: runtime.clone(),
                },
                ready,
                window,
                cx,
            )
        });
        let uploads = crate::meeting::upload::Uploads::global(cx);
        let summary_jobs = crate::workspace::SummaryJobs::global(cx);
        let upload_runtime = runtime.clone();
        let mut subscriptions = vec![
            cx.observe(&live, |this, _, cx| this.live_changed(cx)),
            cx.subscribe(&live, |this, _, event, cx| this.capture_event(event, cx)),
            cx.subscribe(&uploads, move |_, _, event, cx| {
                if let crate::meeting::upload::UploadEvent::Transcribed(session) = event {
                    let session = session.clone();
                    let runtime = upload_runtime.clone();
                    crate::workspace::SummaryJobs::global(cx).update(cx, |jobs, cx| {
                        jobs.claim_auto_summary(runtime, session, cx);
                    });
                }
            }),
            cx.subscribe(&summary_jobs, |this, _, event, cx| {
                if let crate::workspace::SummaryEvent::Completed { session, title, .. } = event {
                    this.summary_completed(session.clone(), title, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                if this.main_window_active != active {
                    this.main_window_active = active;
                    this.sync_recording_reminder(cx);
                    if active {
                        this.floating_pinned_session = None;
                    } else if let Some(product) = &this.product {
                        product.update(cx, |product, cx| product.cancel_shortcut_capture(cx));
                    }
                    this.sync_product_window_hidden(cx);
                    if active {
                        this.pending_floating_bar = None;
                        this.sync_floating_bar(cx);
                    } else {
                        this.pending_floating_bar = Some(cx.spawn(async move |this, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.pending_floating_bar = None;
                                this.sync_floating_bar(cx);
                            });
                        }));
                    }
                }
            }),
            cx.on_focus_lost(window, |this, window, cx| {
                if this.closing || this.writers_paused {
                    this.focus.focus(window, cx);
                } else if this.product.is_none()
                    && !this.instruction.read(cx).is_active()
                    && !startup::is_active(cx)
                    && !lock::is_gated(cx)
                {
                    cx.focus_view(&this.workspace, window);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&workspace, window, |this, _, event, window, cx| {
                this.workspace_event(event, window, cx)
            }),
            cx.observe(&workspace, |this, workspace, cx| {
                this.sync_recording_reminder(cx);
                if let Some(pending) = &this.pending_product
                    && workspace.read(cx).current_route() != pending.workspace_route
                {
                    this.pending_product = None;
                }
            }),
            cx.subscribe_in(
                &workspace,
                window,
                |this, _, event, window, cx| match event {
                    WorkspaceAction::SidebarChanged => this.fit_page(window, cx),
                    WorkspaceAction::LibraryNotOpened => this.show_library_failure(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe(&workspace, |this, _, event, cx| match event {
                WorkspaceAction::SidebarChanged => cx.notify(),
                WorkspaceAction::OpenShared(id) => this.mount_shared(id.to_string(), false, cx),
                WorkspaceAction::OpenNoteWindow(id) => this.open_note_window(id.clone(), cx),
                WorkspaceAction::RetryStartup => this.relaunch(cx),
                WorkspaceAction::LibraryNotOpened => {}
                WorkspaceAction::PinnedChanged(routes) => this.save_pins(routes.clone(), cx),
                WorkspaceAction::OpenFloatingPanel => {
                    this.floating_pinned_session = this
                        .meeting_host
                        .live()
                        .read(cx)
                        .current()
                        .filter(|live| live.mode == crate::meeting::live::SessionMode::Active)
                        .map(|live| live.session.clone());
                    this.sync_floating_bar(cx);
                    this.meeting_host.show_floating(cx);
                }
            }),
            cx.observe_global::<crate::product::account::Account>(|this, cx| {
                this.refresh_brief_after_account_or_client(false, cx);
                let runtime = this.runtime.clone();
                this.meeting_host
                    .live()
                    .clone()
                    .update(cx, |live, cx| live.follow_account(&runtime, cx));
                cx.notify();
            }),
            cx.observe_global::<crate::product::cloud::attachments::AttachmentsSynced>(
                |this, cx| {
                    let generation = cx
                        .try_global::<crate::product::cloud::attachments::AttachmentsSynced>()
                        .map_or(0, |synced| synced.0);
                    crate::editor::AttachmentService::notify_synced(generation);
                    let service = crate::editor::AttachmentService::new(
                        this.runtime.clone(),
                        this.editor_vault.clone(),
                    )
                    .with_generation(generation);
                    if let Some(editor) = &this.editor {
                        let session_id = editor.read(cx).init.session_id.clone();
                        editor.update(cx, |editor, cx| {
                            editor.set_attachment_service(service.clone(), cx)
                        });
                        this.workspace.update(cx, |workspace, cx| {
                            workspace.set_editor_content(&session_id, editor.clone().into(), cx)
                        });
                    }
                    if cx.has_global::<MeetingServices>() {
                        cx.update_global::<MeetingServices, _>(|_, _| {});
                    }
                    this.note_windows
                        .retain(|_, window| window.read(cx).is_ok());
                    for window in this.note_windows.values() {
                        let _ = window.update(cx, |_, _, cx| cx.notify());
                    }
                    cx.refresh_windows();
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &automation,
                window,
                |this, _, request: &crate::meeting::automation::Request, window, cx| {
                    this.automation_request(request, window, cx)
                },
            ),
            cx.subscribe(&automation, |this, _, observed, cx| {
                this.meeting_observed(observed, cx)
            }),
            cx.observe(&automation, |this, _, cx| this.sync_recording_reminder(cx)),
            cx.observe_global::<lock::AppLock>({
                let mut seen = lock::times_gated(cx);
                move |this, cx| {
                    let times = lock::times_gated(cx);
                    if times > seen {
                        this.cancel_pending_start(cx);
                    }
                    seen = times;
                    this.sync_recording_reminder(cx);
                }
            }),
            cx.observe_global::<crate::platform::context_menu::NativeMenu>(|this, cx| {
                this.cancel_recording_reminder(cx)
            }),
            cx.observe_window_visibility(window, |this, visibility, _, cx| {
                if !visibility.is_visible() {
                    this.cancel_recording_reminder(cx);
                }
            }),
        ];
        subscriptions.push(lock::install(&runtime, window, cx));
        startup::install(&runtime, cx);
        subscriptions.push(cx.observe_global::<startup::StartupGate>(|_, cx| cx.notify()));
        subscriptions.push(cx.observe_self(|this, cx| this.publish_ready_update(cx)));
        subscriptions.push(cx.observe_window_appearance(window, |_, _, cx| cx.notify()));
        #[cfg(target_os = "linux")]
        subscriptions.push(cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()));
        let recording_shortcut =
            crate::recording_shortcut::RecordingShortcut::install(runtime.clone(), cx);
        let dictation = match crate::dictation::Dictation::install(runtime.clone(), cx) {
            Ok(dictation) => {
                subscriptions.push(cx.subscribe(&dictation, |this, _, failed, cx| {
                    let crate::dictation::DictationFailed(message) = failed;
                    this.status(crate::i18n::message_resolved(message, cx), cx)
                }));
                Some(dictation)
            }
            Err(error) => {
                tracing::warn!(%error, "dictation is unavailable");
                None
            }
        };
        crate::product::settings::apply_stored_preferences(&runtime, cx);
        let pins_runtime = runtime.clone();
        let pins_store = shipping_store.clone();
        cx.spawn(async move |this, cx| {
            let mut state = pins_runtime.state();
            loop {
                if matches!(
                    *state.borrow_and_update(),
                    desktop_runtime::RuntimeState::Ready
                ) {
                    break;
                }
                if matches!(*state.borrow(), desktop_runtime::RuntimeState::Closed(_)) {
                    return;
                }
                if state.changed().await.is_err() {
                    return;
                }
            }
            let result = match pins::load(&pins_runtime, pins_store) {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok((revision, routes)) => {
                    this.pins_revision = Some(revision);
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.restore_pinned(&routes, cx);
                        workspace.set_pin_persistence(true);
                    });
                }
                Err(error) => {
                    let (message, locale) = pins::load_error(&error, cx);
                    toasts::show(
                        toasts::Toast::error(message)
                            .locale(locale)
                            .id(PINS_FAILED_TOAST),
                        cx,
                    );
                }
            });
            let _ = this.update(cx, |_, cx| {
                release_notes::offer_after_update(pins_runtime.clone(), cx)
            });
        })
        .detach();
        let startup_runtime = runtime.clone();
        let telemetry_store = shipping_store.clone();
        let editor_vault = storage.vault();
        let pending_update = storage.pending_update();
        let tray_settings = match shipping_store.clone() {
            Some(store) => lifecycle::TraySettings::Shipping(store),
            None => lifecycle::TraySettings::File(profile.join("tray.json")),
        };
        let (effects, mut commands) = Effects::channel(runtime.clone());
        #[cfg(test)]
        let host_effects = effects.clone();
        let flush_effects = effects.clone();
        let instruction = cx.new(|cx| instruction::Instruction::new(window.window_handle(), cx));
        subscriptions.push(
            cx.subscribe_in(&instruction, window, |this, _, event, window, cx| {
                this.instruction_event(event, window, cx)
            }),
        );
        let card = instruction.downgrade();
        let host = NativeHost::install(
            cx,
            move |_, _| flush_effects.flush_drafts(),
            move |url, handoff, cx| instruction::hand_off(card.clone(), url, handoff, cx),
        );
        cx.spawn(async move |this, cx| {
            while let Some(command) = commands.next().await {
                match command {
                    HostCommand::Flush(reply) => {
                        let result = match this.update(cx, |this, cx| this.flush_drafts(cx)) {
                            Ok(flush) => flush.await,
                            Err(_) => Err(ServiceError::Closed),
                        };
                        let _ = reply.send(result);
                    }
                    HostCommand::Pause(reply) => {
                        let result = match this.update(cx, |this, cx| this.pause_writers(cx)) {
                            Ok(flush) => flush.await,
                            Err(_) => Err(ServiceError::Closed),
                        };
                        if result.is_err() {
                            let _ = this.update(cx, |this, cx| {
                                if this.writers_paused {
                                    this.resume_writers(cx);
                                }
                            });
                        }
                        let _ = reply.send(result);
                    }
                    HostCommand::Resume(reply) => {
                        let result = this
                            .update(cx, |this, cx| {
                                this.resume_writers(cx);
                            })
                            .map_err(|_| ServiceError::Closed);
                        let _ = reply.send(result);
                    }
                    HostCommand::Relaunch(reply) => {
                        crate::platform::windows::request_restart(
                            crate::platform::windows::Restart::App,
                        );
                        let _ = reply.send(Ok(()));
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                        let _ = this.update(cx, |this, cx| this.request_quit(cx));
                    }
                }
            }
        })
        .detach();
        let vault = editor_vault.clone();
        #[cfg(debug_assertions)]
        let test_capture = cx
            .try_global::<crate::meeting::capture::TestCapture>()
            .cloned();
        #[cfg(any(test, debug_assertions))]
        let held_startup = cx.try_global::<HeldStartup>().and_then(|held| {
            held.0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
        });
        let startup = cx.background_executor().spawn(async move {
            let mut state = startup_runtime.state();
            loop {
                match state.borrow_and_update().clone() {
                    desktop_runtime::RuntimeState::Ready => break,
                    desktop_runtime::RuntimeState::Closed(result) => {
                        return result.and(Err(ServiceError::Closed));
                    }
                    _ => {}
                }
                state.changed().await.map_err(|_| ServiceError::Closed)?;
            }
            #[cfg(any(test, debug_assertions))]
            if let Some(held) = held_startup {
                held.await.map_err(|_| ServiceError::Closed)??;
            }
            if let Some(store) = shipping_store {
                let imported =
                    crate::product::onboarding::import_shipping(&startup_runtime, store).await;
                if let Err(error) = imported {
                    tracing::warn!(%error, "the shipping app's onboarding state was not read");
                }
            }
            if let Ok(reply) = crate::product::settings::watch(&startup_runtime)
                && let Ok(watch) = reply.receive().await
            {
                let snapshot =
                    crate::product::settings::decode(&watch.snapshots.borrow().rows).ok();
                let _ = watch.unsubscribe().await;
                if let Some(snapshot) = snapshot {
                    crate::telemetry::apply_consent(&snapshot);
                    crate::telemetry::sync_settings_properties(&snapshot);
                }
            }
            if let Some(mirror) = shipping_webview {
                crate::shipping_webview::import(&mirror, &profile);
            }
            let native =
                NativeServices::new(startup_runtime.clone(), storage, effects.clone(), host).await;
            crate::telemetry::restore_identity_finished();
            crate::telemetry::track(
                "app_started",
                &[(
                    "app_start_ms",
                    serde_json::json!(crate::telemetry::app_start_ms()),
                )],
            );
            crate::telemetry::track("app_opened", &[]);
            crate::telemetry::track_first_open_if_needed(telemetry_store.as_ref());
            let native = native?;
            let storage = Arc::new(ProfileStorage {
                root: profile,
                vault: vault.clone(),
            });
            let audio_vault = vault.clone();
            let recovery_runtime = startup_runtime.clone();
            let prepared = match startup_runtime.service(move |_| async move {
                recovery::prepare_startup(&recovery_runtime, vault).await
            }) {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let (interrupted, recovery_error) = match prepared {
                Ok(sessions) => (sessions, None),
                Err(error) => {
                    tracing::error!(%error, "interrupted capture recovery failed on startup");
                    (Vec::new(), Some(error))
                }
            };
            let (audio, resolver): (Arc<dyn anlg_audio::AudioProvider>, _) = (
                Arc::new(anlg_audio_actual::ActualAudio),
                native.providers.start_resolver(),
            );
            #[cfg(debug_assertions)]
            let (audio, resolver) =
                test_capture.map_or((audio, resolver), |test| test.wire(&native.providers));
            let capture = CaptureService::spawn(startup_runtime.clone(), audio, storage, resolver)?;
            let services = MeetingServices {
                capture,
                playback: Playback::spawn()?,
                vault: audio_vault,
            };
            effects.attach(&services);
            let capture = services.capture.clone();
            let ai = native
                .providers
                .ai_services(Arc::new(move |session| capture.is_active(session)))?;
            Ok((services, native, ai, interrupted, recovery_error))
        });
        let ready_runtime = runtime.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let deadline = async move {
                if runtime_bridge::ready(&ready_runtime).await {
                    executor.timer(NATIVE_STARTUP_TIMEOUT).await;
                } else {
                    futures::future::pending::<()>().await;
                }
            };
            futures::pin_mut!(deadline);
            let mut startup = startup;
            let result = match futures::future::select(&mut startup, deadline).await {
                futures::future::Either::Left((result, _)) => result,
                futures::future::Either::Right(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.native_startup_failed(
                            crate::i18n::source_message(
                                crate::i18n::NATIVE_STARTUP_TIMED_OUT,
                                &[("seconds", &NATIVE_STARTUP_TIMEOUT.as_secs().to_string())],
                            ),
                            cx,
                        )
                    });
                    startup.await
                }
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok((services, native, ai, interrupted, recovery_error)) => {
                    this.startup_error = None;
                    toasts::dismiss(STARTUP_FAILED_TOAST, cx);
                    this.workspace
                        .update(cx, |workspace, cx| workspace.set_native_startup(Ok(()), cx));
                    cx.set_global(services.clone());
                    cx.set_global(ai);
                    cx.set_global(native.providers.clone());
                    this.subscriptions
                        .push(crate::product::providers::configure_when_paid(
                            native.providers.clone(),
                            crate::product::processing::os_in_eu(),
                            cx,
                        ));
                    if let Some(dictation) = &this.dictation {
                        let voice = dictation.read(cx).voice(native.providers.clone());
                        cx.set_global(voice);
                    }
                    let vault = services.vault.clone();
                    this.start_retention(vault.clone(), services.capture.activities.clone(), cx);
                    this.services = Some(services);
                    let calendar = crate::workspace::calendar_accounts::HostCalendarAccounts::new(
                        this.runtime.clone(),
                        native.local.clone(),
                        native.cloud.service.clone(),
                    );
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.set_calendar_accounts(Some(Arc::new(calendar)), cx)
                    });
                    if let Some(cloud) = native.cloud.service.clone() {
                        this.watch_cloud(cloud, cx);
                    }
                    cloud_api::start(&native, cx);
                    this.native = Some(native);
                    if let Some(pending) = this.pending_product.take()
                        && this.workspace.read(cx).current_route() == pending.workspace_route
                    {
                        let window = this.window;
                        let view = cx.entity().downgrade();
                        let route = pending.route;
                        let expected = pending.workspace_route;
                        let section = pending.settings_section;
                        cx.defer(move |cx| {
                            let _ = cx.update_window(window, |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    if this.product.is_none()
                                        && this.workspace.read(cx).current_route() == expected
                                    {
                                        this.open_product_with_section(route, section, window, cx);
                                    }
                                });
                            });
                        });
                    }
                    this.start_schedule(cx);
                    this.watch_preferences(cx);
                    this.start_lifecycle(cx);
                    this.watch_updates(cx);
                    this.open_onboarding_if_needed(cx);
                    if let Some(error) = recovery_error {
                        this.status(
                            crate::i18n::tf_resolved(
                                "Interrupted recording recovery failed: {error}",
                                &[("error", &crate::i18n::service_error(&error, cx).0)],
                                cx,
                            ),
                            cx,
                        );
                    }
                    lock::recover_interrupted(this.runtime.clone(), interrupted, cx);
                    lock::resume_deferred_recoveries(cx);
                }
                Err(error) => {
                    this.pending_product = None;
                    this.native_startup_failed(error.to_string(), cx);
                }
            });
        })
        .detach();
        let trial_dialogs = cx
            .new(|cx| crate::product::trial::TrialDialogs::new(runtime.clone(), trial_mirror, cx));
        subscriptions.push(cx.subscribe(
            &trial_dialogs,
            |this, _, _: &crate::product::trial::ReferFriend, cx| {
                this.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(Route::settings("referrals"), true, cx)
                })
            },
        ));
        subscriptions.push(cx.subscribe(
            &trial_dialogs,
            |this, _, _: &crate::product::trial::OpenProviderSettings, cx| {
                this.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(Route::settings("transcription"), true, cx)
                })
            },
        ));
        #[cfg(not(target_os = "macos"))]
        cx.set_global(QuitDrainClosing(false));
        let app_weak = cx.weak_entity();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            let _ = app_weak.update(cx, |this, cx| {
                if !(this.closing || this.writers_paused) {
                    return;
                }
                if is_quit_shortcut(&event.keystroke) {
                    if this.drain_timed_out && crate::ui::a11y::is_window_input_blocked(window, cx)
                    {
                        cx.stop_propagation();
                    }
                    return;
                }
                if crate::ui::a11y::is_window_input_blocked(window, cx) {
                    cx.stop_propagation();
                }
            });
        }));
        subscriptions.push(cx.observe_keystrokes(|this, event, window, cx| {
            if window.window_handle() == this.window
                && !this.gate_active
                && !this.dialog_covers_onboarding(cx)
                && let Some(product) = &this.product
            {
                product.update(cx, |product, cx| product.tab(&event.keystroke, window, cx));
            }
        }));
        Self {
            window: window.window_handle(),
            focus: cx.focus_handle(),
            restore_focus: None,
            pre_gate_focus: None,
            gate_active: false,
            #[cfg(test)]
            force_window_chrome: false,
            notifications: notifications::Notifications::default(),
            schedule: Default::default(),
            preferences_task: None,
            runtime,
            chrome: chrome::Chrome::default(),
            workspace,
            editor: None,
            meeting_host,
            welcome_demo: None,
            main_window_active: window.is_window_active(),
            pending_floating_bar: None,
            pending_starts: Vec::new(),
            floating_pinned_session: None,
            automation,
            recording_reminder: Default::default(),
            dictation,
            _recording_shortcut: recording_shortcut,
            product: None,
            pending_product: None,
            startup_error: None,
            trial_dialogs,
            device_approval,
            instruction,
            services: None,
            native: None,
            storage_channel,
            storage_root,
            editor_vault,
            writers_paused: false,
            activities_frozen: None,
            #[cfg(test)]
            host_effects,
            background_cancel: desktop_runtime::CancellationToken::new(),
            lifecycle: lifecycle::Lifecycle::new(tray_settings, pending_update),
            toasts,
            capture_notice: None,
            closing: false,
            drain_timed_out: false,
            drained: false,
            subscriptions,
            editor_subscriptions: Vec::new(),
            product_subscriptions: Vec::new(),
            pins_revision: None,
            pins_saving: false,
            pins_pending: None,
            note_windows: Default::default(),
            note_subscriptions: Default::default(),
        }
    }

    pub fn native_event(
        &mut self,
        event: crate::native_events::NativeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::native_events::NativeEvent;
        match event {
            NativeEvent::About => self.show_about(cx),
            NativeEvent::Quit => self.quit_now(window, cx),
            NativeEvent::Action(action) => self.lifecycle_action(action, window, cx),
            NativeEvent::ToggleRecording => self.toggle_recording(window, cx),
            NativeEvent::DeepLink { raw, .. } => {
                let link = desktop_runtime::deeplink::DeepLink::parse(&raw);
                if let Ok(desktop_runtime::deeplink::DeepLink::Integration(callback)) = &link
                    && !crate::product::cloud::accept_integration_callback(callback)
                {
                    tracing::warn!(
                        "Ignored an integration callback for a page this app did not open"
                    );
                    return;
                }
                if let Ok(link) = &link
                    && instruction::dismissed_by(link)
                {
                    self.instruction.update(cx, |card, cx| card.dismiss(cx));
                    if let desktop_runtime::deeplink::DeepLink::Integration(callback) = link {
                        self.workspace
                            .update(cx, |view, cx| view.integrations_changed(cx));
                        if callback.disconnected_connection_id.is_none() {
                            self.refresh_brief_after_integrations_changed(cx);
                        }
                    }
                }
                match link {
                    Ok(desktop_runtime::deeplink::DeepLink::ShareAccount { share_id }) => {
                        self.open_shared(share_id, false, cx)
                    }
                    Ok(desktop_runtime::deeplink::DeepLink::ShareHandoff { request_id }) => {
                        self.open_shared(request_id, true, cx)
                    }
                    Ok(desktop_runtime::deeplink::DeepLink::OnboardingComplete) => {
                        if let Some(session) = self
                            .services
                            .as_ref()
                            .and_then(|services| services.capture.take_update(u64::MAX).session)
                        {
                            self.stop_welcome_demo(session, cx)
                        }
                    }
                    Ok(desktop_runtime::deeplink::DeepLink::Integration(callback)) => {
                        let Some(native) = &self.native else {
                            return;
                        };
                        let calendar = native.local.calendar.clone();
                        let runtime = self.runtime.clone();
                        let is_calendar = matches!(
                            callback.integration_id.as_str(),
                            "google-calendar" | "outlook"
                        );
                        let return_to = callback.return_to.clone();
                        let job = runtime.clone().service(move |services| async move {
                            calendar
                                .reconcile(&runtime, callback, services.shutdown_requested)
                                .await
                        });
                        cx.spawn(async move |this, cx| {
                            let result = async { job?.receive().await }.await;
                            let _ = this.update(cx, |this, cx| match result {
                                Ok(()) => {
                                    if is_calendar {
                                        this.workspace.update(cx, |view, cx| {
                                            view.refresh_calendar_accounts(cx)
                                        });
                                    }
                                    if matches!(
                                        return_to.as_deref(),
                                        Some("calendar" | "settings-calendar")
                                    ) {
                                        this.leave_product(Route::Calendar, cx);
                                    }
                                    toasts::localized_success(
                                        crate::i18n::t_resolved("Integration refreshed.", cx),
                                        cx,
                                    );
                                }
                                Err(error) => this.status_error(&error, cx),
                            });
                        })
                        .detach();
                    }
                    Ok(link) => {
                        let cloud = self
                            .native
                            .as_ref()
                            .and_then(|native| native.cloud.service.clone());
                        let Some(cloud) = cloud else {
                            self.status(
                                crate::i18n::t_resolved(
                                    "Configure cloud sign-in before opening this link.",
                                    cx,
                                ),
                                cx,
                            );
                            return;
                        };
                        cx.spawn(async move |this, cx| {
                            let is_auth =
                                matches!(link, desktop_runtime::deeplink::DeepLink::Auth { .. });
                            let billing =
                                matches!(link, desktop_runtime::deeplink::DeepLink::BillingRefresh);
                            let download_labels = match &link {
                                desktop_runtime::deeplink::DeepLink::Auth(callback) => {
                                    callback.download_labels()
                                }
                                _ => Vec::new(),
                            };
                            let result = match url::Url::parse(&raw) {
                                Ok(url) if is_auth => {
                                    use crate::product::processing;
                                    let in_eu = processing::sign_in_country(&url)
                                        .is_some_and(|country| processing::is_eu_country(&country));
                                    if in_eu {
                                        cx.update(|cx| {
                                            cx.set_global(processing::SignedInFromEu(true))
                                        });
                                    }
                                    cloud.handle_deep_link(url).await.map(|_| ())
                                }
                                Ok(_) => cloud.refresh(billing).await,
                                Err(_) => Err(ServiceError::Failed("Invalid deep link".into())),
                            };
                            let _ = this.update(cx, |this, cx| match result {
                                Ok(_) => {
                                    if is_auth {
                                        let properties = download_labels
                                            .into_iter()
                                            .map(|(key, value)| {
                                                (key, serde_json::Value::String(value))
                                            })
                                            .collect::<Vec<_>>();
                                        crate::telemetry::track("user_signed_in", &properties);
                                    } else if !billing {
                                        cloud.notify_manual_refresh(false);
                                    }
                                    cloud.publish_account(cx);
                                    toasts::localized_success(
                                        crate::i18n::t_resolved("Account updated.", cx),
                                        cx,
                                    )
                                }
                                Err(error) => this.status_error(&error, cx),
                            });
                        })
                        .detach();
                    }
                    Err(error) => self.status_error(&error, cx),
                }
            }
        }
    }

    fn open_shared(&mut self, id: String, handoff: bool, cx: &mut Context<Self>) {
        if !self
            .workspace
            .update(cx, |workspace, cx| workspace.can_close(cx))
        {
            return;
        }
        if self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.read(cx).is_dirty())
        {
            self.status(
                crate::i18n::t_resolved("Save the note before opening a shared note.", cx),
                cx,
            );
            return;
        }
        if handoff {
            self.leave_product(Route::SharedPreview(id.clone().into()), cx);
            self.mount_shared(id, true, cx);
            return;
        }
        let route = Route::SharedSession(id.clone().into());
        let cloud = self
            .native
            .as_ref()
            .and_then(|native| native.cloud.service.clone())
            .filter(|_| crate::product::account::current(cx).signed_in());
        let Some(cloud) = cloud else {
            self.leave_product(route, cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            let _ = cloud
                .refresh_shared(id, desktop_runtime::CancellationToken::new())
                .await;
            let _ = this.update(cx, |this, cx| this.leave_product(route, cx));
        })
        .detach();
    }

    fn mount_shared(&mut self, id: String, preview: bool, cx: &mut Context<Self>) {
        let route = if preview {
            Route::SharedPreview(id.clone().into())
        } else {
            Route::SharedSession(id.clone().into())
        };
        if self.product.is_some() || self.workspace.read(cx).current_route() != route {
            return;
        }
        let runtime = self.runtime.clone();
        let view = cx.new(|cx| {
            crate::product::sharing::shared_note::SharedNoteView::new(runtime, id, preview, cx)
        });
        self.workspace.update(cx, |workspace, cx| {
            workspace.set_route_content(route, view.into(), cx)
        });
    }

    fn summary_completed(&mut self, session: SessionId, title: &str, cx: &mut Context<Self>) {
        crate::meeting::automation::summary_ready(&session, title, cx);
        self.workspace.update(cx, |workspace, cx| {
            workspace.run_automations(
                crate::workspace::automation_runner::Trigger::NoteEnhanced,
                session,
                cx,
            );
        });
    }

    pub fn native_tick(&mut self, cx: &mut Context<Self>) {
        self.sync_recording_title(cx);
        self.poll_downloads(cx);
        let Some(services) = &self.services else {
            return;
        };
        let update = services.capture.take_update(u64::MAX);
        let capturing = matches!(
            update.phase,
            Phase::Loading | Phase::Listening | Phase::Finalizing
        ) || !services.capture.saving_in_background().is_empty();
        self.workspace
            .update(cx, |workspace, cx| workspace.set_capturing(capturing, cx));
        self.schedule_capture_phase(cx);
    }

    fn capture_event(&mut self, event: &CaptureEvent, cx: &mut Context<Self>) {
        let (session, setup, background, outcome) = match event {
            CaptureEvent::Changed(update, _) => {
                if matches!(
                    update.phase,
                    Phase::Loading | Phase::Listening | Phase::Finalizing
                ) {
                    self.cancel_recording_reminder(cx);
                }
                return;
            }
            CaptureEvent::Started {
                session,
                provider,
                setup,
                substituted,
            } => {
                self.remember_recording(session, cx);
                let provider = serde_json::json!(provider.as_ref());
                crate::telemetry::track("recording_started", &[("provider", provider)]);
                if let Some(setup) = *setup {
                    self.recording_without_transcript(setup, cx);
                    self.capture_notice = Some((session.clone(), true));
                }
                if let Some(substituted) = *substituted {
                    toasts::localized_info(
                        crate::meeting::live::on_device_notice_resolved(substituted, cx),
                        cx,
                    );
                }
                return;
            }
            CaptureEvent::Ended {
                session,
                setup,
                background,
                outcome,
            } => (session.clone(), setup, background, outcome),
            CaptureEvent::Abandoned {
                session,
                transcribed,
            } => {
                lock::capture_ended(session, cx);
                self.drop_capture_notice(std::slice::from_ref(session), cx);
                if *transcribed {
                    self.workspace
                        .update(cx, |workspace, cx| workspace.finish_abandoned(session, cx));
                } else {
                    self.workspace.update(cx, |workspace, cx| {
                        workspace.abandoned_unfinished(session, cx)
                    });
                }
                return;
            }
            CaptureEvent::Recovered(session) => {
                self.workspace
                    .update(cx, |workspace, cx| workspace.finish_abandoned(session, cx));
                return;
            }
        };
        self.remember_recording(&session, cx);
        lock::capture_ended(&session, cx);
        let setup = setup.filter(|_| {
            self.capture_notice
                .as_ref()
                .is_some_and(|(notice, _)| *notice == session)
        });
        let audio_stopped_at_ms = match outcome {
            Ok(audio_stopped_at_ms) => *audio_stopped_at_ms,
            Err((stage, error)) => {
                self.drop_capture_notice(std::slice::from_ref(&session), cx);
                let properties = crate::telemetry::failure_properties(error, stage);
                crate::telemetry::track("recording_failed", &properties);
                if *background {
                    self.status_error(error, cx);
                }
                return;
            }
        };
        crate::telemetry::track("recording_completed", &[]);
        if let Some(setup) = setup {
            self.recorded_without_transcript(setup, cx);
            self.capture_notice = None;
        }
        if let Some(stopped_at_ms) = audio_stopped_at_ms {
            crate::telemetry::track(
                "recording_failed",
                &[
                    ("failure_stage", serde_json::json!("capture")),
                    ("error_code", serde_json::json!("capture_interrupted")),
                    ("retryable", serde_json::json!(false)),
                    ("attempt", serde_json::json!(1)),
                ],
            );
            self.audio_stopped(stopped_at_ms, cx);
        }
        self.meeting_completed(session, cx);
    }

    fn meeting_completed(&mut self, session: SessionId, cx: &mut Context<Self>) {
        crate::meeting::automation::capture_completed(cx);
        if !self.closing && !self.shutdown_begun() {
            crate::meeting::upload::Uploads::global(cx).update(cx, |uploads, cx| {
                uploads.capture_transcribed(session.clone(), cx)
            });
        }
        self.workspace.update(cx, |workspace, cx| {
            workspace.run_automations(
                crate::workspace::automation_runner::Trigger::MeetingCompleted,
                session,
                cx,
            )
        });
    }

    pub(super) fn has_window_chrome(&self) -> bool {
        #[cfg(test)]
        if self.force_window_chrome {
            return true;
        }
        !cfg!(target_os = "macos")
    }

    fn sync_input_blocked(&self, cx: &mut gpui::App) {
        #[cfg(not(target_os = "macos"))]
        cx.set_global(QuitDrainClosing(self.closing));
        crate::ui::a11y::set_window_input_blocked(
            self.window,
            self.closing || self.writers_paused,
            cx,
        );
    }

    pub(crate) fn is_quitting(&self) -> bool {
        self.closing
    }

    pub(super) fn resume_writers(&mut self, cx: &mut Context<Self>) {
        self.writers_paused &= self.drained;
        self.activities_frozen = None;
        self.sync_input_blocked(cx);
        if self.closing || self.drained || self.shutdown_begun() {
            cx.notify();
            return;
        }
        self.background_cancel = desktop_runtime::CancellationToken::new();
        self.refresh_brief_after_account_or_client(false, cx);
        crate::editor::AttachmentService::resume_imports(&self.editor_vault);
        if let Some(ai) = cx.try_global::<crate::meeting::ai_view::AiViewServices>() {
            ai.ai.resume_chat();
        }
        if let Some(jobs) = crate::workspace::SummaryJobs::try_global(cx) {
            jobs.update(cx, |jobs, cx| jobs.resume_all(cx));
        }
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| {
                editor.unlock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
            });
        }
        let note = self.workspace.read(cx).note().clone();
        note.update(cx, |note, cx| note.resume_summaries(cx));
        for window in self.note_windows.values() {
            let _ = window.update(cx, |view, _, cx| view.resume(cx));
        }
        if let Some(cloud) = self.native.as_ref().and_then(|n| n.cloud.service.clone()) {
            cx.spawn(async move |this, cx| {
                let paused = this
                    .update(cx, |this, _| this.writers_paused || this.closing)
                    .unwrap_or(true);
                if !paused && cloud.refresh(false).await.is_ok() {
                    cloud.notify_manual_refresh(false);
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn can_flush_drafts(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pins_saving
            || !self.workspace.read(cx).saving.is_empty()
            || self.pins_pending.is_some()
            || self.note_windows.values().any(|window| {
                window
                    .read(cx)
                    .is_ok_and(|view| view.note().read(cx).has_unsaved_title(cx))
            })
        {
            return false;
        }
        let mounted_editor = self
            .editor
            .as_ref()
            .map(|editor| editor.read(cx).init.session_id.clone());
        self.workspace.update(cx, |view, cx| {
            view.can_flush_to_close(mounted_editor.as_ref(), cx)
        })
    }

    fn start_draft_flushes(
        &mut self,
        pause: bool,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        let dirty_editor = pause
            .then(|| {
                self.editor
                    .as_ref()
                    .filter(|editor| editor.read(cx).is_dirty())
                    .cloned()
            })
            .flatten();
        let editor_flush = self.editor.as_ref().map(|editor| {
            editor.update(cx, |editor, cx| {
                if pause {
                    editor.lock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
                }
                editor.flush()
            })
        });
        let main_note = self.workspace.read(cx).note().clone();
        let summaries = main_note.update(cx, |note, cx| note.flush_summaries(pause, cx));
        let transcript = main_note.update(cx, |note, cx| note.flush_transcript(pause, cx));
        let mut dirty_notes = Vec::new();
        if pause {
            if !summaries.is_empty() {
                dirty_notes.push(main_note);
            }
            for window in self.note_windows.values() {
                if let Ok(note) = window.read(cx).map(|view| view.note())
                    && note.read(cx).has_unsaved_summary(cx)
                {
                    dirty_notes.push(note);
                }
            }
        }
        let notes = self
            .note_windows
            .values()
            .filter_map(|window| {
                window
                    .update(cx, |view, _, cx| {
                        if pause {
                            view.pause(cx)
                        } else {
                            view.flush(false, cx)
                        }
                    })
                    .ok()
            })
            .collect::<Vec<_>>();
        let (wake_tx, mut wake_rx) = futures::channel::mpsc::unbounded::<()>();
        let rename_failed = Arc::new(AtomicBool::new(false));
        let mut subscriptions = Vec::new();
        if let Some(editor) = &dirty_editor {
            let tx = wake_tx.clone();
            subscriptions.push(cx.observe(editor, move |_, _, _| {
                let _ = tx.unbounded_send(());
            }));
        }
        for note in &dirty_notes {
            let tx = wake_tx.clone();
            subscriptions.push(cx.observe(note, move |_, _, _| {
                let _ = tx.unbounded_send(());
            }));
            let tx = wake_tx.clone();
            let failed = rename_failed.clone();
            subscriptions.push(cx.subscribe(note, move |_, _, event: &NoteEvent, _| {
                if matches!(event, NoteEvent::RenameFailed) {
                    failed.store(true, Ordering::SeqCst);
                    let _ = tx.unbounded_send(());
                }
            }));
        }
        drop(wake_tx);
        let runtime = self.runtime.clone();
        Box::pin(cx.spawn(async move |_, cx| -> desktop_runtime::Result<()> {
            let _subscriptions = subscriptions;
            let mut first_error = None;
            if let Some(flush) = editor_flush
                && let Err(error) = flush
                    .await
                    .map_err(|_| ServiceError::Closed)
                    .and_then(|result| result)
            {
                first_error.get_or_insert(error);
            }
            for summary in summaries.into_iter().chain(transcript) {
                if let Err(error) = summary
                    .await
                    .map_err(|_| ServiceError::Closed)
                    .and_then(|result| result)
                {
                    first_error.get_or_insert(error);
                }
            }
            for note in notes {
                if let Err(error) = note.await {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            if let Some(editor) = dirty_editor {
                let editor = editor.downgrade();
                while editor
                    .read_with(cx, |editor, _| editor.is_dirty())
                    .map_err(|_| ServiceError::Closed)?
                {
                    if wake_rx.next().await.is_none() {
                        return Err(ServiceError::Closed);
                    }
                }
            }
            for note in dirty_notes {
                let note = note.downgrade();
                loop {
                    if rename_failed.load(Ordering::SeqCst) {
                        return Err(ServiceError::Failed("Title save failed.".into()));
                    }
                    let (unsaved_summary, renaming, unsaved_title) = note
                        .read_with(cx, |note, cx| {
                            (
                                note.has_unsaved_summary(cx),
                                note.is_renaming(),
                                note.has_unsaved_title(cx),
                            )
                        })
                        .map_err(|_| ServiceError::Closed)?;
                    match (unsaved_summary, renaming, unsaved_title) {
                        (false, false, false) => break,
                        (false, false, true) => return Err(ServiceError::Busy),
                        _ => {
                            if wake_rx.next().await.is_none() {
                                return Err(ServiceError::Closed);
                            }
                        }
                    }
                }
            }
            runtime.flush()?.receive().await
        }))
    }

    fn flush_drafts(
        &mut self,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if !self.can_flush_drafts(cx) {
            return Box::pin(async { Err(ServiceError::Busy) });
        }
        self.start_draft_flushes(false, cx)
    }

    fn open_note_window(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.note_windows
            .retain(|_, window| window.read(cx).is_ok());
        self.note_subscriptions
            .retain(|id, _| self.note_windows.contains_key(id));
        if let Some(window) = self.note_windows.get(&id) {
            let _ = window.update(cx, |_, window, _| window.activate_window());
            return;
        }
        if self.note_windows.len() >= 16 || self.writers_paused || self.closing {
            self.status(
                crate::i18n::t_resolved(
                    "Close a note window or finish pending work before opening another.",
                    cx,
                ),
                cx,
            );
            return;
        }
        let request = self
            .runtime
            .open_session(id, desktop_runtime::CancellationToken::new());
        cx.spawn(async move |this, cx| {
            let result = match request {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                let result = result.and_then(|note| {
                    let id = note.summary.id.clone();
                    if this.closing || this.writers_paused || this.note_windows.len() >= 16 {
                        return Err(ServiceError::Busy);
                    }
                    if let Some(window) = this.note_windows.get(&id) {
                        let _ = window.update(cx, |_, window, _| window.activate_window());
                        return Ok(());
                    }
                    let options = crate::platform::windows::WindowIdentity::Note(id.clone())
                        .options(None, cx)?;
                    let runtime = this.runtime.clone();
                    let vault = this.editor_vault.clone();
                    let workspace = this.workspace.downgrade();
                    let app = cx.weak_entity();
                    let window = cx
                        .open_window(options, move |window, cx| {
                            cx.new(|cx| {
                                let mut view = crate::note_window::NoteWindow::new(
                                    runtime, note, vault, workspace, window, cx,
                                );
                                view.set_app(app);
                                view
                            })
                        })
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    let view = window
                        .update(cx, |_, _, cx| cx.entity())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                    let subscriptions = this.note_window_subscriptions(&view, cx);
                    this.note_subscriptions.insert(id.clone(), subscriptions);
                    this.note_windows.insert(id, window);
                    Ok(())
                });
                if let Err(error) = result {
                    this.status_error(&error, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn pause_writers(
        &mut self,
        cx: &mut Context<Self>,
    ) -> BoxFuture<'static, desktop_runtime::Result<()>> {
        if self.closing
            || self.drained
            || self.shutdown_begun()
            || self.services.as_ref().is_some_and(|s| {
                matches!(
                    s.capture.take_update(u64::MAX).phase,
                    Phase::Loading | Phase::Listening | Phase::Finalizing
                ) || !s.capture.saving_in_background().is_empty()
            })
            || !self.can_flush_drafts(cx)
        {
            return Box::pin(async { Err(ServiceError::Busy) });
        }
        let Ok(frozen) = self
            .services
            .as_ref()
            .map(|services| services.capture.activities.freeze())
            .transpose()
        else {
            return Box::pin(async { Err(ServiceError::Busy) });
        };
        self.activities_frozen = frozen;
        self.writers_paused = true;
        self.sync_input_blocked(cx);
        self.background_cancel.cancel();
        self.cancel_brief_schedule(cx);
        let drain_summaries = crate::workspace::SummaryJobs::try_global(cx)
            .map(|jobs| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        let drain_chat = cx
            .try_global::<crate::meeting::ai_view::AiViewServices>()
            .map(|ai| ai.ai.pause_chat());
        cx.notify();
        let drain_imports = crate::editor::AttachmentService::pause_imports(&self.editor_vault);
        let drain_timeout = cx.background_executor().timer(Duration::from_secs(10));
        let flush = self.start_draft_flushes(true, cx);
        let cloud = self.native.as_ref().and_then(|n| n.cloud.service.clone());
        let runtime = self.runtime.clone();
        Box::pin(async move {
            let drain_background = futures::future::join3(
                drain_imports,
                async move {
                    if let Some(drain_summaries) = drain_summaries {
                        drain_summaries.await;
                    }
                },
                async move {
                    if let Some(drain_chat) = drain_chat {
                        drain_chat.await;
                    }
                },
            );
            let drained = {
                let drain = std::pin::pin!(drain_background);
                let timeout = std::pin::pin!(drain_timeout);
                matches!(
                    futures::future::select(drain, timeout).await,
                    futures::future::Either::Left(_)
                )
            };
            if !drained {
                return Err(ServiceError::Failed(
                    "Background writes did not finish in time; try again once the transfer completes."
                        .into(),
                ));
            }
            flush.await?;
            if let Some(cloud) = cloud {
                cloud.shutdown().await?;
            }
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute("PRAGMA wal_checkpoint(TRUNCATE)".into(), vec![])
                        .await
                        .map_err(|e| ServiceError::Failed(e.to_string().into()))?;
                    Ok(())
                })?
                .receive()
                .await
        })
    }

    fn watch_cloud(&mut self, cloud: crate::product::cloud::CloudServices, cx: &mut Context<Self>) {
        self.trial_dialogs
            .update(cx, |dialogs, _| dialogs.set_cloud(cloud.clone()));
        enterprise_capture::watch(cloud.clone(), cx);
        cx.set_global(crate::product::sharing::SharingCloud(cloud.clone()));
        cx.set_global(crate::product::cloud::calls::AccountCloud(Arc::new(
            cloud.clone(),
        )));
        team_invitations::watch(cx);
        let session_audio_locks = self
            .services
            .as_ref()
            .map(|services| services.capture.activities.session_audio_locks())
            .unwrap_or_default();
        attachment_sync::watch(
            cloud.clone(),
            self.editor_vault.clone(),
            session_audio_locks,
            cx,
        );
        shared_notes::watch(cloud.clone(), self.editor_vault.clone(), cx);
        device_approval::watch(cloud.clone(), cx);
        let mut identities = cloud.identities();
        let identity_cloud = cloud.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let identity = identities.borrow_and_update().clone();
                let client = identity_cloud
                    .automation_client_for_identity(&identity)
                    .ok();
                let _ = this.update(cx, |this, cx| {
                    let status = identity_cloud.clone();
                    this.automation.update(cx, |automation, cx| {
                        automation.set_account(
                            identity.account_id.clone(),
                            Some(Arc::new(move || status.sync_status().last_sync_at_ms)),
                            cx,
                        )
                    });
                    this.workspace.update(cx, |view, cx| {
                        view.set_viewer(identity.account_id.clone(), cx);
                        view.set_automation_client(client.clone(), cx);
                    });
                    if let Some(product) = &this.product {
                        product.update(cx, |view, cx| view.set_scope(identity_cloud.scope(), cx));
                    }
                    identity_cloud.publish_account(cx);
                    if client.is_some() {
                        this.refresh_brief_after_account_or_client(true, cx);
                    }
                    cx.notify();
                });
                if identities.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();
        account_refresh::watch(cloud, cx);
    }

    fn save_pins(&mut self, routes: Arc<[Route]>, cx: &mut Context<Self>) {
        if self.pins_saving {
            self.pins_pending = Some(routes);
            return;
        }
        let Some(base) = self.pins_revision.clone() else {
            return;
        };
        let unchanged = self.pins_pending.is_none() && base.holds(&routes);
        let shipping = crate::shipping_store::ShippingStore::get(cx);
        let reply = match pins::save(&self.runtime, shipping, base, routes.clone()) {
            Ok(reply) => reply,
            Err(error) => {
                self.pins_pending = Some(routes);
                let (error, _) = pins::save_error(&error, cx);
                self.status(
                    crate::i18n::tf_resolved("Pins not saved: {error}", &[("error", &error)], cx),
                    cx,
                );
                return;
            }
        };
        self.pins_saving = true;
        self.pins_pending = None;
        cx.spawn(async move |this, cx| {
            let result = reply.receive().await;
            let _ = this.update(cx, |this, cx| {
                this.pins_saving = false;
                match result {
                    Ok(revision) => this.pins_revision = Some(revision),
                    Err(_) if unchanged => {
                        tracing::warn!("unchanged pinned tabs were not saved again");
                    }
                    Err(error) => {
                        this.pins_pending.get_or_insert(routes);
                        let (error, _) = pins::save_error(&error, cx);
                        this.status(
                            crate::i18n::tf_resolved(
                                "Pins not saved: {error}",
                                &[("error", &error)],
                                cx,
                            ),
                            cx,
                        );
                        return;
                    }
                }
                if let Some(routes) = this.pins_pending.take() {
                    this.save_pins(routes, cx);
                }
            });
        })
        .detach();
    }

    fn start_retention(
        &self,
        vault: PathBuf,
        activities: retention::Activities,
        cx: &mut Context<Self>,
    ) {
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let paused = this
                    .update(cx, |this, _| this.writers_paused || this.closing)
                    .unwrap_or(true);
                if !paused {
                    let (work, vault, activities) =
                        (runtime.clone(), vault.clone(), activities.clone());
                    let reply = runtime.service(move |services| async move {
                        let shutdown = services.shutdown_requested.clone();
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                            result = retention::sweep(&work, vault, activities) => result,
                        }
                    });
                    match async { reply?.receive().await }.await {
                        Err(ServiceError::Closed | ServiceError::Cancelled) => break,
                        Err(error) => tracing::warn!(%error, "audio retention sweep failed"),
                        Ok(()) => {}
                    }
                }
                cx.background_executor().timer(retention::SWEEP_EVERY).await;
                if this.update(cx, |_, _| ()).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn status(&mut self, message: impl Into<toasts::Localized>, cx: &mut Context<Self>) {
        toasts::localized_error(message, cx);
    }

    fn status_error(&mut self, error: &ServiceError, cx: &mut Context<Self>) {
        self.status(crate::i18n::service_error(error, cx), cx);
    }

    fn native_startup_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.workspace.update(cx, |workspace, cx| {
            workspace.set_native_startup(Err(error.clone().into()), cx)
        });
        let message = crate::i18n::tf_resolved(
            "Meeting startup failed: {error}",
            &[("error", &crate::i18n::message_resolved(&error, cx).0)],
            cx,
        );
        let workspace = self.workspace.read(cx);
        if workspace.library_failure(cx).is_none() || workspace.current_route() != Route::Home {
            self.startup_failed_toast(message, cx);
        }
        self.startup_error = Some(error);
        if crate::workspace::library_not_opened(&self.runtime, cx).is_none() {
            self.watch_preferences(cx);
        }
        self.watch_updates(cx);
    }

    fn show_library_failure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.read(cx);
        let notice = workspace.library_failure_focus.clone();
        if notice.is_rendered(window) {
            notice.focus(window, cx);
            cx.notify();
        } else if let Some(message) = workspace.library_failure(cx) {
            self.startup_failed_toast(message, cx);
        }
    }

    fn startup_failed_toast(&mut self, message: (String, &'static str), cx: &mut Context<Self>) {
        let (message, locale) =
            crate::workspace::library_not_opened(&self.runtime, cx).unwrap_or(message);
        let view = cx.weak_entity();
        let retry = crate::i18n::t_resolved("Retry", cx);
        toasts::show(
            toasts::Toast::error(message)
                .locale(locale)
                .id(STARTUP_FAILED_TOAST)
                .localized_action(retry, move |_, cx| {
                    let _ = view.update(cx, |this, cx| this.relaunch(cx));
                }),
            cx,
        );
    }

    fn relaunch(&mut self, cx: &mut Context<Self>) {
        crate::platform::windows::request_restart(crate::platform::windows::Restart::App);
        self.request_quit(cx);
    }

    fn workspace_event(
        &mut self,
        event: &WorkspaceEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorkspaceEvent::AttachFile(id) => {
                if let Some(editor) = &self.editor
                    && &editor.read(cx).init.session_id == id
                {
                    editor.update(cx, |editor, cx| editor.choose_attachment(cx));
                }
            }
            WorkspaceEvent::SessionsDeleted(ids) => {
                if self
                    .editor
                    .as_ref()
                    .is_some_and(|editor| ids.contains(&editor.read(cx).init.session_id))
                {
                    self.editor_subscriptions.clear();
                    self.editor = None;
                }
                self.drop_capture_notice(ids, cx);
                self.close_note_windows(ids, cx);
                cx.notify();
            }
            WorkspaceEvent::OpenEditor {
                session_id,
                document,
            } => self.open_editor(session_id.clone(), document.clone(), window, cx),
            WorkspaceEvent::Meeting(intent) => self.open_meeting(intent.clone(), window, cx),
            WorkspaceEvent::MeetingCompleted(session) => {
                self.meeting_completed(session.clone(), cx)
            }
            WorkspaceEvent::Product(route) => self.open_product(route.clone(), window, cx),
        }
    }

    fn open_editor(
        &mut self,
        session_id: SessionId,
        document: DocumentSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = &self.editor
            && editor.read(cx).init.session_id == session_id
        {
            editor.read(cx).resume_watch();
            self.workspace.update(cx, |workspace, cx| {
                workspace.set_editor_content(&session_id, editor.clone().into(), cx)
            });
            return;
        }
        if let Some(editor) = self.editor.take_if(|editor| editor.read(cx).is_dirty()) {
            let id = editor.read(cx).init.session_id.clone();
            let parked = (editor, std::mem::take(&mut self.editor_subscriptions));
            self.workspace
                .update(cx, |workspace, _| workspace.saving.insert(id, parked));
        }
        if let Some((editor, subscriptions)) = self
            .workspace
            .update(cx, |workspace, _| workspace.saving.remove(&session_id))
        {
            let paused = self.writers_paused || self.closing;
            editor.update(cx, |editor, cx| {
                editor.set_read_only_reason(EditorReadOnlyReason::WritersPaused, paused, cx)
            });
            (self.editor, self.editor_subscriptions) = (Some(editor), subscriptions);
            return self.open_editor(session_id, document, window, cx);
        }
        self.pending_product = None;
        let return_focus = self.workspace.read(cx).focus_handle(cx);
        let editor = cx.new(|cx| {
            let mut editor = EditorPane::new(
                LaneContext {
                    runtime: self.runtime.clone(),
                },
                EditorInit {
                    session_id: session_id.clone(),
                    document,
                    return_focus,
                },
                window,
                cx,
            );
            editor.configure_attachments(self.editor_vault.clone(), cx);
            editor.take_remote_revisions_when_blank();
            if self.writers_paused || self.closing {
                editor.lock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
            }
            let records = cx.new(|cx| {
                crate::workspace::MeetingRecords::new(
                    self.runtime.clone(),
                    crate::editor::AttachmentService::new(
                        self.runtime.clone(),
                        self.editor_vault.clone(),
                    ),
                    session_id.clone(),
                    cx,
                )
            });
            editor.set_footer(Some(records.into()), cx);
            editor
        });
        self.editor_subscriptions = vec![
            cx.subscribe(&editor, |this, editor, event, cx| match event {
                EditorEvent::Dirty { session_id, dirty } => {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.set_session_dirty(session_id.clone(), *dirty, cx)
                    })
                }
                EditorEvent::Saved(snapshot) => {
                    let dirty = editor.read(cx).is_dirty();
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.set_session_dirty(snapshot.session_id.clone(), dirty, cx)
                    });
                }
                EditorEvent::SaveFailed { session_id, .. }
                    if this.workspace.read(cx).current_route()
                        != Route::Session(session_id.clone()) =>
                {
                    this.status(
                        crate::i18n::t_resolved(
                            "A note you left was not saved; reopen it to retry.",
                            cx,
                        ),
                        cx,
                    )
                }
                EditorEvent::SaveFailed { session_id, .. } => {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.set_session_dirty(session_id.clone(), true, cx)
                    });
                }
                EditorEvent::Typed => {
                    let chat = this.workspace.read(cx).chat().clone();
                    chat.update(cx, |chat, cx| chat.memo_typed(cx))
                }
                EditorEvent::MentionHuman(id) => this.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(Route::Human(id.0.clone()), false, cx)
                }),
                EditorEvent::OpenLink(url) => {
                    if let Some(address) = crate::editor::system_address(url) {
                        cx.open_url(&address);
                    } else {
                        this.status(
                            crate::i18n::t_resolved(
                                "This link scheme is not supported by the native preview.",
                                cx,
                            ),
                            cx,
                        );
                    }
                }
                EditorEvent::OpenAttachment(id) => {
                    let attachments = crate::editor::AttachmentService::new(
                        this.runtime.clone(),
                        this.editor_vault.clone(),
                    );
                    let session = editor.read(cx).init.session_id.clone();
                    let id = id.0.to_string();
                    let runtime = this.runtime.clone();
                    cx.spawn(async move |this, cx| {
                        let result = async {
                            let attachment = attachments
                                .resolve(session, id, desktop_runtime::CancellationToken::new())
                                .await
                                .map_err(|error| ServiceError::Failed(error.into()))?;
                            runtime
                                .service(move |_| async move {
                                    tokio::task::spawn_blocking(move || {
                                        crate::platform::os::open(attachment.path.as_ref())
                                    })
                                    .await
                                    .map_err(|error| {
                                        ServiceError::Failed(error.to_string().into())
                                    })?
                                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
                                })?
                                .receive()
                                .await
                        }
                        .await;
                        if let Err(error) = result {
                            let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
                        }
                    })
                    .detach();
                }
            }),
            cx.subscribe(&editor, |this, _, event, cx| match event {
                EditorRequest::OpenSession(id) => this.workspace.update(cx, |workspace, cx| {
                    workspace.open_session(SessionId(id.clone().into()), cx)
                }),
                EditorRequest::OpenOrganization(id) => {
                    this.workspace.update(cx, |workspace, cx| {
                        workspace.open_route(Route::Organization(id.clone().into()), false, cx)
                    })
                }
                EditorRequest::OpenTask(route) => this.workspace.update(cx, |workspace, cx| {
                    workspace.open_route(route.clone(), true, cx)
                }),
                EditorRequest::MentionSearch { .. } => {}
            }),
        ];
        self.workspace.update(cx, |workspace, cx| {
            workspace.set_editor_content(&session_id, editor.clone().into(), cx)
        });
        self.editor = Some(editor);
        cx.notify();
    }

    pub(super) fn sync_floating_bar(&mut self, cx: &mut Context<Self>) {
        let active_session = self
            .meeting_host
            .live()
            .read(cx)
            .current()
            .filter(|live| live.mode == crate::meeting::live::SessionMode::Active)
            .map(|live| &live.session);
        if active_session != self.floating_pinned_session.as_ref() {
            self.floating_pinned_session = None;
        }
        let enabled = !self.lifecycle.quit_hidden
            && self.notifications.floating_bar_enabled()
            && ((!self.main_window_active && self.pending_floating_bar.is_none())
                || (active_session.is_some()
                    && active_session == self.floating_pinned_session.as_ref()));
        if let Err(error) = self
            .meeting_host
            .sync_floating(enabled, self.services.as_ref(), cx)
        {
            self.status_error(&error, cx);
        }
    }

    fn join_welcome_demo(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        let stop = desktop_runtime::CancellationToken::new();
        if let Some((_, previous)) = self.welcome_demo.replace((session.clone(), stop.clone())) {
            previous.cancel();
        }
        cx.spawn(async move |this, cx| {
            let result: desktop_runtime::Result<()> = async {
                if !crate::product::onboarding::demo::is_welcome(&runtime, session.clone()).await? {
                    return Ok(());
                }
                let token = crate::product::onboarding::demo::token();
                let (bound, port) = futures::channel::oneshot::channel();
                let ended = runtime.service({
                    let token = token.clone();
                    let stop = stop.clone();
                    move |services| async move {
                        tokio::select! {
                            _ = services.shutdown_requested.cancelled() => Ok(false),
                            ended = crate::product::onboarding::demo::wait_for_end(bound, token, stop) => ended,
                        }
                    }
                })?;
                let Ok(port) = port.await else {
                    return ended.receive().await.map(|_| ());
                };
                if stop.is_cancelled() {
                    return Ok(());
                }
                this.update(cx, |_, cx| {
                    cx.open_url(&crate::product::onboarding::demo::link(port, &token))
                })
                .map_err(|_| ServiceError::Closed)?;
                if ended.receive().await? {
                    this.update(cx, |this, cx| this.stop_welcome_demo(session, cx))
                        .map_err(|_| ServiceError::Closed)?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
            }
        })
        .detach();
    }

    fn stop_welcome_demo(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let Some(services) = self.services.clone() else {
            return;
        };
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result: desktop_runtime::Result<()> = async {
                if crate::product::onboarding::demo::is_welcome(&runtime, session.clone()).await?
                    && let Some(capture) = services
                        .capture
                        .active_capture()
                        .filter(|capture| *capture.session_id == *session.0)
                {
                    services
                        .capture
                        .stop_capture(capture)?
                        .await
                        .map_err(|_| ServiceError::Closed)??;
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
            }
        })
        .detach();
    }

    fn live_changed(&mut self, cx: &mut Context<Self>) {
        let changes = self.meeting_host.recording_changes(cx);
        if !changes.is_empty() {
            let recording = changes
                .iter()
                .find(|(_, active)| *active)
                .map(|(session, _)| session.clone());
            let runtime = self.runtime.clone();
            self.meeting_host.live().clone().update(cx, |live, cx| {
                live.follow_note_speakers(&runtime, recording, cx)
            });
        }
        for (session, active) in changes {
            if !active
                && let Some((_, stop)) = self.welcome_demo.take_if(|(demo, _)| *demo == session)
            {
                stop.cancel();
            }
            self.workspace.update(cx, |workspace, cx| {
                workspace.set_recording(session, active, cx)
            });
        }
        self.sync_floating_bar(cx);
    }

    fn open_meeting(&mut self, intent: MeetingIntent, _: &mut Window, cx: &mut Context<Self>) {
        let started = match &intent {
            MeetingIntent::Start { session_id } => Some(session_id.clone()),
            MeetingIntent::Stop { .. } => None,
        };
        let Some(reply) = self.send_meeting(intent, cx) else {
            if let Some(session) = started {
                self.start_answered(&session, cx);
            }
            return;
        };
        if let Some(session) = &started {
            self.pending_starts.push((session.clone(), true));
            toasts::dismiss(RECORDING_MISSED, cx);
        }
        cx.spawn(async move |this, cx| {
            let result = host::acknowledged(reply).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(session) = &started {
                    if let Some(index) = this.pending_starts.iter().position(|(s, _)| s == session)
                    {
                        this.pending_starts.remove(index);
                    }
                    this.start_answered(session, cx);
                }
                match (result, started) {
                    (Ok(()), Some(session)) => this.join_welcome_demo(session, cx),
                    (Ok(()), None) => {}
                    (Err(error), _) => this.capture_failed(&error, cx),
                }
            });
        })
        .detach();
    }

    fn start_answered(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| workspace.start_answered(session, cx));
    }

    fn cancel_pending_start(&mut self, cx: &mut Context<Self>) {
        let unsent = self
            .workspace
            .update(cx, |workspace, cx| workspace.cancel_unsent_start(cx));
        let mut cancelled = unsent || self.recording_reminder_pressed();
        if let Some(services) = &self.services {
            for (session, _) in self.pending_starts.iter().filter(|(_, manual)| *manual) {
                cancelled |= services.capture.cancel_start(session);
            }
        }
        if cancelled {
            self.start_missed_by_lock(cx);
        }
    }

    fn start_missed_by_lock(&mut self, cx: &mut Context<Self>) {
        if lock::is_gated(cx) {
            toasts::hide_for_lock(cx);
        }
        self.workspace.update(cx, |workspace, cx| {
            workspace.recording_missed(LOCKED_BEFORE_RECORDING, cx)
        });
    }

    fn send_meeting(
        &mut self,
        intent: MeetingIntent,
        cx: &mut Context<Self>,
    ) -> Option<desktop_runtime::Result<host::Reply>> {
        match &intent {
            MeetingIntent::Start { .. } => self.cancel_recording_reminder(cx),
            MeetingIntent::Stop { sessions } => {
                for session in sessions {
                    self.remember_recording(session, cx);
                }
            }
        }
        if matches!(intent, MeetingIntent::Start { .. })
            && (self.writers_paused || self.closing || self.drained || self.shutdown_begun())
        {
            self.status(
                crate::i18n::t_resolved("Finish pending work before starting capture.", cx),
                cx,
            );
            return None;
        }
        let Some(services) = self.services.clone() else {
            match &self.startup_error {
                Some(error) => {
                    let message = crate::i18n::tf_resolved(
                        "Meeting services failed to start: {error}",
                        &[("error", &crate::i18n::message_resolved(error, cx).0)],
                        cx,
                    );
                    self.startup_failed_toast(message, cx)
                }
                None => self.status(
                    crate::i18n::t_resolved(
                        "Meeting services are still starting. Try again shortly.",
                        cx,
                    ),
                    cx,
                ),
            }
            return None;
        };
        self.pending_product = None;
        Some(match intent {
            MeetingIntent::Start { session_id } => host::start(&services, session_id),
            MeetingIntent::Stop { sessions } => services.capture.stop_sessions(sessions),
        })
    }

    fn open_product(&mut self, route: ProductRoute, window: &mut Window, cx: &mut Context<Self>) {
        self.open_product_with_section(route, None, window, cx);
    }

    fn open_product_with_section(
        &mut self,
        route: ProductRoute,
        section: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(native) = &self.native else {
            if let Some(error) = &self.startup_error {
                let message = crate::i18n::tf_resolved(
                    "Native services failed to start: {error}",
                    &[("error", &crate::i18n::message_resolved(error, cx).0)],
                    cx,
                );
                self.startup_failed_toast(message, cx);
            }
            let workspace_route = self.workspace.read(cx).current_route();
            let settings_section = section.or_else(|| match (&route, &workspace_route) {
                (ProductRoute::Settings, Route::Settings(section)) => Some(section.to_string()),
                _ => None,
            });
            self.pending_product = Some(PendingProduct {
                route,
                workspace_route,
                settings_section,
            });
            return;
        };
        self.pending_product = None;
        let local = native.local.clone();
        let cloud = native.cloud.service.clone();
        let scope = cloud.as_ref().map(|c| c.scope()).unwrap_or_default();
        if self
            .product
            .as_ref()
            .is_some_and(|product| !product.update(cx, |product, cx| product.can_close(cx)))
        {
            return;
        }
        let settings = !matches!(route, ProductRoute::Onboarding);
        let left_note =
            settings && matches!(self.workspace.read(cx).current_route(), Route::Settings(_));
        if !left_note
            && self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.read(cx).is_dirty())
        {
            self.status(
                crate::i18n::t_resolved("Save the note before opening this service.", cx),
                cx,
            );
            return;
        }
        if !left_note
            && !self.workspace.update(cx, |workspace, cx| {
                if settings {
                    workspace.can_open_settings(cx)
                } else {
                    workspace.can_close(cx)
                }
            })
        {
            return;
        }
        let general_settings = matches!(route, ProductRoute::Settings);
        let settings_section = section.or_else(|| match self.workspace.read(cx).current_route() {
            Route::Settings(section) => Some(section.to_string()),
            _ => None,
        });
        let product = cx.new(|cx| {
            ProductPane::with_services(
                LaneContext {
                    runtime: self.runtime.clone(),
                },
                route,
                local,
                cloud,
                scope,
                window,
                cx,
            )
        });
        if general_settings && let Some(section) = settings_section {
            product.update(cx, |product, cx| product.navigate_section(&section, cx));
        }
        self.product_subscriptions = vec![
            cx.observe(&product, |_, _, cx| cx.notify()),
            cx.subscribe(&product, |this, _, event, cx| match event {
                ProductEvent::NavigateWorkspace => this.leave_product(Route::Home, cx),
                ProductEvent::OpenSession(id) => this.leave_product(Route::Session(id.clone()), cx),
                ProductEvent::Failed(error) => this.status_error(error, cx),
            }),
            cx.subscribe(
                &product,
                |this, _, _: &crate::product::RestartToUpdate, cx| this.apply_update(false, cx),
            ),
            cx.subscribe(&product, |this, _, event: &OpenContact, cx| {
                this.leave_product(Route::Human(event.0.clone()), cx)
            }),
            cx.subscribe(&product, |this, _, event: &OpenWorkspaceSection, cx| {
                let route = match event.0 {
                    "contacts" => Route::Contacts,
                    "folders" => Route::Folders,
                    "templates" => Route::Templates,
                    "automations" => Route::Automations,
                    "calendar" => Route::Calendar,
                    "changelog" => return this.leave_product_to(Route::Changelog, true, cx),
                    _ => Route::settings(event.0),
                };
                this.leave_product(route, cx);
            }),
        ];
        self.product = Some(product);
        let note = self.workspace.read(cx).note().clone();
        note.update(cx, |note, _| note.drop_meeting_info());
        self.fit_page(window, cx);
        self.sync_product_window_hidden(cx);
        cx.notify();
    }

    fn dialog_covers_onboarding(&self, cx: &gpui::App) -> bool {
        self.product
            .as_ref()
            .is_some_and(|product| matches!(product.read(cx).route, ProductRoute::Onboarding))
            && (self.trial_dialogs.read(cx).is_open() || self.device_approval.read(cx).is_open())
    }

    fn fit_page(&self, window: &mut Window, cx: &mut gpui::App) {
        let settings = match &self.product {
            Some(product) => !matches!(product.read(cx).route, ProductRoute::Onboarding),
            None => matches!(self.workspace.read(cx).current_route(), Route::Settings(_)),
        };
        self.workspace
            .update(cx, |workspace, cx| workspace.fit_page(settings, window, cx));
    }

    fn open_onboarding_if_needed(&mut self, cx: &mut Context<Self>) {
        let runtime = self.runtime.clone();
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let key = crate::product::onboarding::NEEDED_KEY.into();
            let stored = crate::product::local::data::setting_value(&runtime, key).await;
            if stored.is_ok_and(|value| crate::product::onboarding::needed(value.as_ref())) {
                let _ = cx.update_window(window, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.open_product(ProductRoute::Onboarding, window, cx)
                    })
                });
            }
        })
        .detach();
    }

    fn leave_product(&mut self, route: Route, cx: &mut Context<Self>) {
        self.leave_product_to(route, false, cx)
    }

    fn leave_product_to(&mut self, route: Route, new_slot: bool, cx: &mut Context<Self>) {
        if self
            .product
            .as_ref()
            .is_some_and(|product| !product.update(cx, |product, cx| product.can_close(cx)))
        {
            return;
        }
        self.pending_product = None;
        self.product = None;
        self.product_subscriptions.clear();
        self.workspace.update(cx, |workspace, cx| {
            workspace.open_route(route, new_slot, cx)
        });
        let view = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = view.update(cx, |this, cx| {
                if this.product.is_none() {
                    let focus = this.workspace.read(cx).focus_handle(cx);
                    let _ = this.window.update(cx, |_, window, cx| {
                        this.fit_page(window, cx);
                        focus.focus(window, cx)
                    });
                }
            });
        });
        cx.notify();
    }

    pub fn request_quit(&mut self, cx: &mut Context<Self>) {
        if !self.closing && !self.drained && self.recording_in_progress() {
            self.confirm_quit_while_recording(cx);
            return;
        }
        self.request_quit_inner(false, cx);
    }

    pub(super) fn request_quit_after_update(&mut self, cx: &mut Context<Self>) {
        self.request_quit_inner(true, cx);
    }

    fn request_quit_inner(&mut self, release_writer_pause_on_abort: bool, cx: &mut Context<Self>) {
        if self.closing {
            if self.drain_timed_out {
                self.force_quit_after_drain(cx);
            }
            return;
        }
        if self.drained
            || matches!(
                *self.runtime.state().borrow(),
                desktop_runtime::RuntimeState::Closed(_)
            )
        {
            crate::telemetry::track("app_exit_requested", &[]);
            quit_drained(cx);
            return;
        }
        if self.pins_saving || self.pins_pending.is_some() {
            if release_writer_pause_on_abort && self.writers_paused {
                self.resume_writers(cx);
            }
            if !self.pins_saving
                && let Some(routes) = self.pins_pending.take()
            {
                self.save_pins(routes, cx);
            }
            toasts::quit_refused(
                crate::i18n::t_resolved(
                    "Pinned tabs are still saving; retry quit after the save completes.",
                    cx,
                ),
                cx,
            );
            return;
        }
        if self
            .product
            .as_ref()
            .is_some_and(|product| !product.update(cx, |product, cx| product.can_close(cx)))
        {
            if release_writer_pause_on_abort && self.writers_paused {
                self.resume_writers(cx);
            }
            toasts::quit_refused(
                crate::i18n::t_resolved("Save or restore product edits before quitting.", cx),
                cx,
            );
            return;
        }
        enum Unsaved {
            Memo(Entity<crate::editor::EditorPane>),
            Title,
            Summary,
            Transcript,
        }
        let flush = self
            .editor
            .clone()
            .filter(|editor| editor.read(cx).is_dirty())
            .map(|editor| {
                (
                    editor.update(cx, |editor, _| editor.flush()),
                    Unsaved::Memo(editor),
                )
            });
        let save_title = !self.writers_paused;
        let note = self.workspace.read(cx).note().clone();
        let title = note
            .update(cx, |note, cx| {
                save_title.then(|| note.save_title(cx)).flatten()
            })
            .map(|flush| (flush, Unsaved::Title));
        let summaries = note.update(cx, |note, cx| note.flush_summaries(true, cx));
        let transcript = note.update(cx, |note, cx| note.flush_transcript(true, cx));
        let flushes = flush
            .into_iter()
            .chain(title)
            .chain(summaries.into_iter().map(|flush| (flush, Unsaved::Summary)))
            .chain(
                transcript
                    .into_iter()
                    .map(|flush| (flush, Unsaved::Transcript)),
            )
            .collect::<Vec<_>>();
        let left = self.workspace.update(cx, |workspace, cx| {
            workspace
                .saving
                .values()
                .map(|(editor, _)| {
                    (
                        editor.update(cx, |editor, _| editor.flush()),
                        Unsaved::Memo(editor.clone()),
                    )
                })
                .collect::<Vec<_>>()
        });
        let notes = self
            .note_windows
            .values()
            .filter_map(|window| {
                let handle = *window;
                window
                    .update(cx, |view, _, cx| {
                        let title = save_title
                            .then(|| view.note().update(cx, |note, cx| note.save_title(cx)))
                            .flatten();
                        match title {
                            Some(title) => futures::future::Either::Right((handle, title)),
                            None => futures::future::Either::Left((handle, view.pause_to_quit(cx))),
                        }
                    })
                    .ok()
            })
            .collect::<Vec<_>>();
        let pending = self
            .workspace
            .update(cx, |workspace, cx| workspace.save_pending(cx));
        self.closing = true;
        self.drain_timed_out = false;
        self.sync_input_blocked(cx);
        self.background_cancel.cancel();
        self.cancel_brief_schedule(cx);
        let drain_summaries = crate::workspace::SummaryJobs::try_global(cx)
            .map(|jobs| jobs.update(cx, |jobs, cx| jobs.pause_all(cx)));
        let drain_chat = cx
            .try_global::<crate::meeting::ai_view::AiViewServices>()
            .map(|ai| ai.ai.pause_chat());
        let drain_imports = crate::editor::AttachmentService::pause_imports(&self.editor_vault);
        let settle_update = self.settle_pending_update(cx);
        cx.notify();
        crate::telemetry::track("app_exit_requested", &[]);
        self.workspace
            .update(cx, |workspace, cx| workspace.confirm_pending_deletions(cx));
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| {
                editor.lock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
            });
        }
        toasts::dismiss("quit", cx);
        self.hide_windows_for_quit(cx);
        let services = self.services.clone();
        let workspace = self.workspace.clone();
        cx.spawn(async move |this, cx| {
            let mut finalized = true;
            let mut draining = false;
            let mut template_unsaved = false;
            let result: desktop_runtime::Result<()> = async {
                let mut saved = Vec::new();
                let summary_cap = cx.background_executor().timer(Duration::from_millis(500));
                let drain = futures::future::join4(
                    drain_imports,
                    settle_update,
                    async move {
                        if let Some(drain_summaries) = drain_summaries {
                            futures::future::select(drain_summaries, summary_cap).await;
                        }
                    },
                    async move {
                        if let Some(drain_chat) = drain_chat {
                            drain_chat.await;
                        }
                    },
                );
                let drain = std::pin::pin!(drain);
                let timeout = std::pin::pin!(cx.background_executor().timer(Duration::from_secs(10)));
                if matches!(
                    futures::future::select(drain, timeout).await,
                    futures::future::Either::Right(_)
                ) {
                    saved.push(Err(ServiceError::Failed(
                        "A chat reply, attachment import or update save did not stop in time; retry quitting.".into(),
                    )));
                }
                for (flush, unsaved) in flushes.into_iter().chain(left) {
                    let result = flush.await.map_err(|_| ServiceError::Closed).and_then(|result| result);
                    saved.push(result.map_err(|error| cx.update(|cx| match unsaved {
                        Unsaved::Memo(memo) => memo.read(cx).flush_error(error, cx),
                        Unsaved::Title => crate::workspace::NoteView::title_flush_error(error, cx),
                        Unsaved::Summary => note.read(cx).flush_error(error, cx),
                        Unsaved::Transcript => note.read(cx).transcript_quit_error(error, cx),
                    })));
                }
                let flush_error = |window: gpui::WindowHandle<crate::note_window::NoteWindow>, (error, unsaved): (ServiceError, crate::note_window::Unsaved), cx: &gpui::AsyncApp| {
                    window
                        .read_with(cx, |view, cx| view.quit_error(error.clone(), unsaved, cx))
                        .unwrap_or(error)
                };
                for note in notes {
                    saved.push(match note {
                        futures::future::Either::Left((window, paused)) => {
                            paused.await.map_err(|error| flush_error(window, error, cx))
                        }
                        futures::future::Either::Right((window, title)) => {
                            match title.await.map_err(|_| ServiceError::Closed).and_then(|result| result) {
                                Ok(()) => match window.update(cx, |view, _, cx| view.pause_to_quit(cx)) {
                                    Ok(paused) => paused.await.map_err(|error| flush_error(window, error, cx)),
                                    Err(_) => Err(ServiceError::Closed),
                                },
                                Err(error) => Err(cx.update(|cx| crate::workspace::NoteView::title_flush_error(error, cx))),
                            }
                        }
                    });
                }
                template_unsaved = saved.iter().all(Result::is_ok);
                saved.push(pending.await.map_err(|error| cx.update(|cx| workspace.read(cx).pending_quit_error(error, cx))));
                template_unsaved &= saved.last().is_some_and(Result::is_err);
                saved.into_iter().collect::<desktop_runtime::Result<()>>()?;
                if save_title {
                    let titles = this
                        .update(cx, |this, cx| {
                            this.workspace
                                .update(cx, |workspace, cx| workspace.save_titles(cx))
                        })
                        .map_err(|_| ServiceError::Closed)?;
                    for title in titles {
                        if !matches!(title.await, Ok(Ok(()))) {
                            return Err(ServiceError::Failed(TITLE_UNSAVED_AT_QUIT.into()));
                        }
                    }
                }
                if let Some(services) = services {
                    services.playback.send(playback::Command::Pause)?;
                    let update = services.capture.take_update(u64::MAX);
                    let saving_at_quit = services.capture.saving_in_background();
                    if matches!(update.phase, Phase::Loading | Phase::Listening | Phase::Finalizing)
                        || !saving_at_quit.is_empty()
                    {
                        let deadline = std::time::Instant::now() + Duration::from_secs(30);
                        let stop = services.capture.stop()?;
                        let cap = std::pin::pin!(cx.background_executor().timer(Duration::from_secs(30)));
                        match futures::future::select(stop, cap).await {
                            futures::future::Either::Left((stopped, _)) => stopped.map_err(|_| ServiceError::Closed)??,
                            futures::future::Either::Right(_) => finalized = false,
                        }
                        while finalized {
                            let update = services.capture.take_update(u64::MAX);
                            let saving = !services.capture.saving_in_background().is_empty();
                            if !saving
                                && matches!(update.phase, Phase::Idle | Phase::Failed)
                                && let Some(error) = services.capture.failed_in_background(&saving_at_quit)
                            {
                                return Err(error);
                            }
                            match update.phase {
                                Phase::Idle if !saving => break,
                                Phase::Failed if !saving && matches!(update.error, Some(ServiceError::Cancelled)) => break,
                                Phase::Failed if !saving => return Err(update.error.unwrap_or(ServiceError::Closed)),
                                _ if std::time::Instant::now() >= deadline => finalized = false,
                                _ => { cx.background_executor().timer(Duration::from_millis(50)).await; }
                            }
                        }
                    }
                }
                this.update(cx, |this, cx| {
                    this.meeting_host.live().update(cx, |live, cx| live.catch_up(cx))
                })
                .map_err(|_| ServiceError::Closed)?;
                let runtime = this.update(cx, |this, cx| {
                    let mounted = this.editor.as_ref().map(|editor| editor.read(cx).init.session_id.clone());
                    let can_close = this.workspace.update(cx, |workspace, cx| {
                        if finalized {
                            workspace.can_flush_to_close(mounted.as_ref(), cx)
                        } else {
                            workspace.can_flush_drafts_to_close(mounted.as_ref(), cx)
                        }
                    });
                    if !can_close {
                        return Err(ServiceError::Failed(TITLE_UNSAVED_AT_QUIT.into()));
                    }
                    Ok(this.runtime.clone())
                }).map_err(|_| ServiceError::Closed)??;
                let drain = cx.update(|cx| runtime_bridge::drain_before_quit(runtime, cx));
                draining = true;
                drain.await
            }.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.closing = false;
                    this.drain_timed_out = false;
                    this.drained = true;
                    this.sync_input_blocked(cx);
                    toasts::dismiss("quit", cx);
                    quit_drained(cx);
                }
                Err(error) if draining && !finalized => {
                    tracing::error!(%error, "quit before the recording finalized; the next launch recovers it");
                    this.drain_timed_out = true;
                    let runtime = this.runtime.clone();
                    cx.spawn(async move |this, cx| {
                        if let Err(error) = runtime.shutdown().await {
                            tracing::error!(%error, "shutdown drain ended with an error");
                        }
                        let _ = this.update(cx, |this, cx| {
                            if !this.drained {
                                this.force_quit_after_drain(cx);
                            }
                        });
                    })
                    .detach();
                }
                Err(error) if draining || this.shutdown_begun() => {
                    this.show_windows_after_quit_stopped(cx);
                    this.finish_drain(error, cx);
                }
                Err(error) => {
                    this.show_windows_after_quit_stopped(cx);
                    this.closing = false;
                    this.drain_timed_out = false;
                    this.save_pending_update(cx);
                    this.sync_input_blocked(cx);
                    if release_writer_pause_on_abort && this.writers_paused {
                        this.resume_writers(cx);
                    } else if !this.writers_paused {
                        crate::editor::AttachmentService::resume_imports(&this.editor_vault);
                        this.background_cancel = desktop_runtime::CancellationToken::new();
                        if let Some(ai) = cx.try_global::<crate::meeting::ai_view::AiViewServices>()
                        {
                            ai.ai.resume_chat();
                        }
                        if let Some(jobs) = crate::workspace::SummaryJobs::try_global(cx) {
                            jobs.update(cx, |jobs, cx| jobs.resume_all(cx));
                        }
                        if let Some(editor) = &this.editor {
                            editor.update(cx, |editor, cx| {
                                editor.unlock_read_only(
                                    crate::editor::EditorReadOnlyReason::WritersPaused,
                                    cx,
                                );
                            });
                        }
                        note.update(cx, |note, cx| note.resume_summaries(cx));
                        for window in this.note_windows.values() { let _ = window.update(cx, |view, _, cx| view.resume(cx)); }
                        this.refresh_brief_after_account_or_client(false, cx);
                        cx.notify();
                    } else {
                        cx.notify();
                    }
                    if !this.writers_paused {
                        note.update(cx, |note, cx| {
                            note.reveal_transcript_conflict(cx);
                        });
                        for window in this.note_windows.values() {
                            let _ = window.update(cx, |view, _, cx| {
                                view.reveal_transcript_conflict(cx);
                            });
                        }
                        let templates_open = this.product.is_none()
                            && this.workspace.read(cx).current_route() == Route::Templates;
                        if template_unsaved && !templates_open {
                            this.leave_product_to(Route::Templates, true, cx);
                        }
                    }
                    toasts::dismiss("quit", cx);
                    crate::native_events::answer_quit_events(false);
                    let (error, _) = crate::i18n::service_error(&error, cx);
                    toasts::quit_refused(
                        crate::i18n::tf_resolved("Quit paused: {error}", &[("error", &error)], cx),
                        cx,
                    );
                }
            });
        }).detach();
    }

    pub(super) fn shutdown_begun(&self) -> bool {
        !matches!(
            *self.runtime.state().borrow(),
            desktop_runtime::RuntimeState::Starting | desktop_runtime::RuntimeState::Ready
        )
    }

    fn show_quit_paused_toast(&self, error: &ServiceError, cx: &mut Context<Self>) {
        let app = cx.entity().downgrade();
        let state = self.runtime.state().borrow().clone();
        let closed = matches!(state, desktop_runtime::RuntimeState::Closed(_));
        let (message, locale) = match state {
            desktop_runtime::RuntimeState::Starting | desktop_runtime::RuntimeState::Ready => {
                let (error, _) = crate::i18n::service_error(error, cx);
                crate::i18n::tf_resolved("Quit paused: {error}", &[("error", &error)], cx)
            }
            desktop_runtime::RuntimeState::Closed(_) => crate::i18n::tf_resolved(
                "Some recent changes may not be saved. Quit and reopen Anarlog to keep working.",
                &[],
                cx,
            ),
            _ => crate::i18n::tf_resolved(
                "Anarlog is still saving your changes and will quit when it's done.",
                &[],
                cx,
            ),
        };
        toasts::show(
            toasts::Toast::error(message)
                .locale(locale)
                .id("quit")
                .sticky()
                .dismissible(!closed)
                .localized_action(crate::i18n::t_resolved("Quit Anyway", cx), move |_, cx| {
                    if app
                        .update(cx, |this, cx| this.force_quit_after_drain(cx))
                        .is_err()
                    {
                        quit_drained(cx);
                    }
                }),
            cx,
        );
    }

    pub(super) fn force_quit_after_drain(&mut self, cx: &mut Context<Self>) {
        self.closing = false;
        self.drain_timed_out = false;
        self.drained = true;
        self.sync_input_blocked(cx);
        toasts::dismiss("quit", cx);
        cx.notify();
        crate::telemetry::track("app_exit_requested", &[]);
        quit_drained(cx);
    }

    pub(crate) fn handle_quit_shortcut_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.drain_timed_out {
            return false;
        }
        if !event.is_held {
            self.force_quit_after_drain(cx);
        }
        true
    }

    fn finish_drain(&mut self, error: ServiceError, cx: &mut Context<Self>) {
        tracing::warn!(%error, "quit is waiting for the shutdown drain");
        self.drain_timed_out = true;
        cx.notify();
        self.show_quit_paused_toast(&error, cx);
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result = runtime.shutdown().await;
            let _ = this.update(cx, |this, cx| {
                if this.drained {
                    return;
                }
                this.closing = false;
                this.drain_timed_out = false;
                this.drained = true;
                this.writers_paused |= result.is_err();
                this.sync_input_blocked(cx);
                cx.notify();
                match result {
                    Ok(()) => {
                        toasts::dismiss("quit", cx);
                        quit_drained(cx);
                    }
                    Err(error) => {
                        tracing::error!(%error, "shutdown drain ended with an error");
                        crate::native_events::answer_quit_events(false);
                        this.show_quit_paused_toast(&error, cx);
                    }
                }
            });
        })
        .detach();
    }
    fn schedule_post_gate_focus_restore(
        &mut self,
        candidate: Option<gpui::FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let _ = view.update(cx, |this, cx| {
                let candidate = candidate.filter(|handle| handle != &this.focus);
                if this.closing || this.writers_paused {
                    if this.restore_focus.is_none() {
                        this.restore_focus = candidate;
                    }
                    return;
                }
                if this.gate_active
                    || startup::is_active(cx)
                    || lock::is_gated(cx)
                    || this.instruction.read(cx).is_active()
                {
                    if this.pre_gate_focus.is_none() {
                        this.pre_gate_focus = candidate;
                    }
                    return;
                }
                if window
                    .focused(cx)
                    .is_some_and(|focused| focused.is_rendered(window))
                {
                    return;
                }
                if let Some(previous) = candidate.filter(|handle| handle.is_rendered(window)) {
                    previous.focus(window, cx);
                } else if this.product.is_none() {
                    this.workspace.focus_handle(cx).focus(window, cx);
                }
            });
        });
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct QuitDrainClosing(bool);

#[cfg(not(target_os = "macos"))]
impl gpui::Global for QuitDrainClosing {}

#[cfg(not(target_os = "macos"))]
pub(crate) fn is_quit_drain_closing(cx: &gpui::App) -> bool {
    cx.try_global::<QuitDrainClosing>()
        .is_some_and(|closing| closing.0)
}

pub(crate) fn is_quit_shortcut(keystroke: &gpui::Keystroke) -> bool {
    let key = keystroke.key.as_str();
    let modifiers = &keystroke.modifiers;
    if cfg!(target_os = "macos") {
        modifiers.platform && !modifiers.control && !modifiers.alt && key.eq_ignore_ascii_case("q")
    } else {
        (modifiers.alt
            && !modifiers.control
            && !modifiers.platform
            && key.eq_ignore_ascii_case("f4"))
            || (modifiers.control
                && !modifiers.alt
                && !modifiers.platform
                && key.eq_ignore_ascii_case("q"))
    }
}

impl Render for ApplicationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::startup_timing::mark_after_frame(window, "first_frame");
        let colors = theme(window);
        let _ = &self.subscriptions;
        self.sync_notice(window, cx);
        let input_blocked = self.closing || self.writers_paused;
        self.sync_input_blocked(cx);
        let startup_active = startup::is_active(cx);
        let lock_gate = (!startup_active).then(|| lock::gate(window, cx)).flatten();
        let instruction_active =
            !startup_active && lock_gate.is_none() && self.instruction.read(cx).is_active();
        let gate_active = startup_active || lock_gate.is_some() || instruction_active;
        if gate_active || input_blocked || self.product.is_some() {
            self.cancel_recording_reminder(cx);
        }
        self.toasts
            .update(cx, |toasts, cx| toasts.set_hidden(gate_active, cx));
        let was_gated = std::mem::replace(&mut self.gate_active, gate_active);
        let gate_entered = !was_gated && gate_active;
        let gate_cleared = was_gated && !gate_active;
        if gate_entered
            && let Some(focused) = window
                .focused(cx)
                .filter(|focused| focused != &self.focus && focused.is_rendered(window))
                .or_else(|| self.restore_focus.clone())
        {
            self.pre_gate_focus = Some(focused);
        }
        let pre_gate = gate_cleared.then(|| self.pre_gate_focus.take()).flatten();
        if input_blocked {
            if self.restore_focus.is_none()
                && let Some(focused) = window.focused(cx)
                && focused != self.focus
                && focused.is_rendered(window)
            {
                self.restore_focus = Some(focused);
            }
            if gate_cleared && self.restore_focus.is_none() {
                self.restore_focus = pre_gate;
            }
            if window
                .focused(cx)
                .is_none_or(|focused| !focused.is_rendered(window))
                || (self.focus.is_rendered(window) && !self.focus.contains_focused(window, cx))
            {
                self.focus.focus(window, cx);
            }
        } else {
            let restore = self.restore_focus.take();
            if self.focus.is_focused(window) {
                if gate_cleared {
                    let candidate = restore.filter(|handle| handle != &self.focus).or(pre_gate);
                    window.blur(cx);
                    self.schedule_post_gate_focus_restore(candidate, window, cx);
                } else if !startup_active
                    && lock_gate.is_none()
                    && !gate_entered
                    && let Some(previous) = restore
                        .as_ref()
                        .filter(|handle| **handle != self.focus && handle.is_rendered(window))
                {
                    previous.focus(window, cx);
                } else if !gate_active && self.product.is_none() {
                    self.workspace.focus_handle(cx).focus(window, cx);
                } else {
                    if gate_active && self.pre_gate_focus.is_none() {
                        self.pre_gate_focus = restore.filter(|handle| handle != &self.focus);
                    }
                    window.blur(cx);
                }
            } else if lock_gate.is_some() {
                if window.focused(cx).is_some() {
                    window.blur(cx);
                }
            } else if gate_cleared {
                self.schedule_post_gate_focus_restore(pre_gate, window, cx);
            }
        }
        let approving = self.device_approval.read(cx).is_open();
        self.trial_dialogs
            .update(cx, |dialogs, cx| dialogs.set_covered(approving, window, cx));
        let body = if let Some(gate) = startup::gate(window, cx) {
            gate.into_any_element()
        } else if let Some(gate) = lock_gate {
            gate.into_any_element()
        } else if instruction_active {
            self.instruction_root(cx).into_any_element()
        } else {
            div()
                .size_full()
                .relative()
                .flex()
                .flex_col()
                .bg(colors.background)
                .text_color(colors.foreground)
                .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    let ignored = this
                        .trial_dialogs
                        .update(cx, |dialogs, cx| dialogs.key_down(event, cx));
                    if ignored
                        || !(this.closing || this.writers_paused)
                            && this.chrome_key(event, window, cx)
                    {
                        cx.stop_propagation();
                    }
                }))
                .capture_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                    if this
                        .trial_dialogs
                        .update(cx, |dialogs, cx| dialogs.key_up(event, cx))
                    {
                        cx.stop_propagation();
                    }
                }))
                .when(self.has_window_chrome(), |view| {
                    view.children(self.title_bar(window, cx))
                })
                .child(
                    div()
                        .id("application-content-scope")
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .when(input_blocked, |view| {
                            view.role(gpui::Role::Group)
                                .a11y_synthetic_children(|builder| {
                                    let node = builder.parent_node();
                                    node.set_hidden();
                                    node.set_disabled();
                                })
                                .capture_any_mouse_down(|_, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                })
                                .capture_any_mouse_up(|_, window, cx| {
                                    window.prevent_default();
                                    cx.stop_propagation();
                                })
                        })
                        .when(self.dialog_covers_onboarding(cx), |view| {
                            view.capture_key_down(|_, _, cx| cx.stop_propagation())
                                .capture_key_up(|_, _, cx| cx.stop_propagation())
                        })
                        .when_some(self.product.clone(), |view, product| view.child(product))
                        .when(self.product.is_none(), |view| {
                            view.child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.workspace.clone()),
                            )
                        })
                        .when(input_blocked, |view| {
                            view.child(
                                div()
                                    .id("application-input-block")
                                    .absolute()
                                    .inset_0()
                                    .bg(colors.background.opacity(0.35))
                                    .occlude()
                                    .on_any_mouse_down(|_, window, cx| {
                                        window.prevent_default();
                                        cx.stop_propagation();
                                    })
                                    .on_scroll(|_, _, cx| {
                                        cx.stop_propagation();
                                    }),
                            )
                        }),
                )
                .child(self.toasts.clone())
                .when_some(
                    self.title_menu(window, cx).filter(|_| !input_blocked),
                    |view, menu| view.child(menu),
                )
                .when(!input_blocked, |view| {
                    view.child(
                        div()
                            .when(approving, |view| {
                                view.capture_key_down(|_, _, cx| cx.stop_propagation())
                                    .capture_key_up(|_, _, cx| cx.stop_propagation())
                            })
                            .child(self.trial_dialogs.clone()),
                    )
                    .child(self.device_approval.clone())
                })
                .into_any_element()
        };
        let root = div()
            .relative()
            .size_full()
            .when(input_blocked, |view| view.track_focus(&self.focus))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.closing || this.writers_paused {
                    if is_quit_shortcut(&event.keystroke) {
                        if this.handle_quit_shortcut_key_down(event, cx) {
                            cx.stop_propagation();
                        }
                        return;
                    }
                    cx.stop_propagation();
                }
            }))
            .child(body)
            .children(crate::platform::windows::window_controls_area(cx));
        crate::i18n::locale_scope("app-locale-root", crate::i18n::SOURCE_LOCALE, root)
    }
}

pub(crate) fn recovery_toast_id(session: &SessionId) -> String {
    format!("capture-recovery-{}", session.0)
}

pub(crate) fn offer_discard(
    runtime: RuntimeHandle,
    vault: PathBuf,
    activities: retention::Activities,
    capture: recovery::InterruptedCapture,
    cx: &mut gpui::App,
) {
    let (session, transcript, retained) = (
        capture.session.clone(),
        capture.transcript.clone(),
        capture.retained,
    );
    toasts::show(
        interrupted_recovery_toast(
            &capture,
            move |_, cx| {
                let work = runtime.clone();
                let activities = activities.clone();
                let (vault, session, transcript) =
                    (vault.clone(), session.clone(), transcript.clone());
                let reply = runtime.service(move |_| async move {
                    recovery::discard(&work, &vault, session, transcript, retained, activities)
                        .await
                });
                cx.spawn(async move |cx| {
                    if let Err(error) = async { reply?.receive().await }.await {
                        cx.update(|cx| {
                            let (error, _) = crate::i18n::service_error(&error, cx);
                            toasts::localized_error(
                                crate::i18n::tf_resolved(
                                    "The interrupted recording could not be discarded: {error}",
                                    &[("error", &error)],
                                    cx,
                                ),
                                cx,
                            )
                        });
                    }
                })
                .detach();
            },
            cx,
        ),
        cx,
    );
}

fn interrupted_recovery_toast(
    capture: &recovery::InterruptedCapture,
    on_discard: impl Fn(&mut Window, &mut gpui::App) + 'static,
    cx: &gpui::App,
) -> toasts::Toast {
    let error = capture
        .result
        .as_ref()
        .err()
        .map(|error| crate::i18n::service_error(error, cx).0)
        .unwrap_or_default();
    let error = error.trim();
    let title = if capture.title.is_empty() {
        crate::i18n::t("Untitled", cx)
    } else {
        &capture.title
    };
    let retry_guidance = if capture.retries_next_launch {
        crate::i18n::t(
            "Anarlog retries at the next launch, or you can discard its unrecovered audio.",
            cx,
        )
    } else {
        crate::i18n::t(
            "Anarlog retries after an update, or you can discard its unrecovered audio.",
            cx,
        )
    };
    let description = if error.is_empty() {
        retry_guidance.to_owned()
    } else if error.ends_with(['.', '!', '?']) {
        format!("{error} {retry_guidance}")
    } else {
        format!("{error}. {retry_guidance}")
    };
    let discard_label = crate::i18n::t_resolved("Discard", cx);
    let (message, locale) = crate::i18n::tf_resolved(
        "The interrupted recording in “{title}” could not be recovered",
        &[("title", title)],
        cx,
    );
    toasts::Toast::warning(message)
        .locale(locale)
        .id(recovery_toast_id(&capture.session))
        .description(description)
        .sticky()
        .dismissible(false)
        .localized_action(discard_label, on_discard)
}

fn quit_drained(cx: &mut gpui::App) {
    #[cfg(target_os = "macos")]
    if let Err(error) = crate::platform::windows::run_requested_restart() {
        crate::telemetry::capture_operational_error(
            "app_restart",
            Some("relaunch"),
            &error.to_string(),
            None,
            None,
        );
        tracing::error!(%error, "the app could not relaunch");
    }
    std::thread::spawn(|| crate::telemetry::close_sentry(Duration::from_secs(2)));
    crate::native_events::answer_quit_events(true);
    cx.quit();
}

#[cfg(test)]
mod attachment_pause_tests {
    use std::{io::Cursor, path::PathBuf, sync::mpsc, time::Duration};

    use desktop_runtime::{CancellationToken, Profile, RuntimeHandle, RuntimeState, ServiceError};
    use futures::channel::oneshot;

    use super::*;

    struct PauseTestApp {
        _profile: tempfile::TempDir,
        runtime: RuntimeHandle,
        session_id: SessionId,
        vault: PathBuf,
        app_entity: Entity<ApplicationView>,
    }

    fn start_pause_test_app(cx: &mut gpui::TestAppContext) -> PauseTestApp {
        crate::platform::os::go_headless();
        cx.executor().allow_parking();
        let profile = tempfile::tempdir().unwrap();
        let (runtime, ready) = crate::runtime_bridge::start(Profile {
            database: profile.path().join("library.sqlite"),
        })
        .unwrap();
        let mut state = runtime.state();
        while matches!(*state.borrow_and_update(), RuntimeState::Starting) {
            futures::executor::block_on(state.changed()).unwrap();
        }
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query("INSERT INTO app_settings (id, value_json) VALUES (?, 'false')")
                        .bind(crate::product::onboarding::NEEDED_KEY)
                        .execute(services.db.pool())
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let created = futures::executor::block_on(
            runtime
                .create_note("Pause barrier note".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let session_id = created.summary.id;

        cx.update(crate::ui::theme::UiFonts::init);
        let root_path = profile.path().to_path_buf();
        let rt = runtime.clone();
        let window = cx.add_window(|window, cx| {
            ApplicationView::new(
                rt,
                ready,
                crate::launch::Storage {
                    channel: None,
                    root: root_path.clone(),
                    database_dir: root_path.clone(),
                    pointer: Some(root_path.join("storage.json")),
                },
                window,
                cx,
            )
        });
        let app_entity = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !cx.read(|cx| app_entity.read(cx).native_ready()) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for ApplicationView native_ready"
            );
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        let vault = cx.read(|cx| app_entity.read(cx).editor_vault.clone());
        PauseTestApp {
            _profile: profile,
            runtime,
            session_id,
            vault,
            app_entity,
        }
    }

    #[gpui::test]
    fn pause_writers_blocks_and_drains_attachment_imports_held_before_first_vault_write(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault.clone());

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (import_done_tx, mut import_done_rx) = oneshot::channel();
        let held_service = service.clone();
        let held_session = session_id.clone();
        cx.spawn(async move |_| {
            let result = held_service
                .import_reader_for_test(
                    held_session,
                    "held.bin".into(),
                    Box::new(move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        Ok(Box::new(Cursor::new(b"should-not-write".to_vec())))
                    }),
                )
                .await;
            let _ = import_done_tx.send(result);
        })
        .detach();
        cx.run_until_parked();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("import worker should start before first vault write");

        let count: i64 = futures::executor::block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    Ok(sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
                        .fetch_one(services.db.pool())
                        .await
                        .unwrap())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(count >= 1);

        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_done_tx.send(pause.await);
        })
        .detach();
        cx.run_until_parked();

        assert!(
            futures::executor::block_on(service.import_bytes(
                session_id.clone(),
                "late.txt".into(),
                b"blocked".to_vec(),
            ))
            .is_err()
        );

        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            pause_done_rx.try_recv().unwrap().is_none(),
            "pause_writers must not finish while an admitted import worker is still active"
        );

        release_tx.send(()).unwrap();
        let drain_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pause_result = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if let Some(result) = pause_done_rx.try_recv().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < drain_deadline,
                "timed out waiting for pause_writers to drain"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        pause_result.unwrap();
        let import_result = loop {
            cx.run_until_parked();
            if let Some(result) = import_done_rx.try_recv().unwrap() {
                break result;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(import_result.is_err());

        let attachments_dir = anlg_fs_sync_core::FsSyncCore::new(vault)
            .resolve_session_dir(session_id.0.as_ref())
            .unwrap()
            .join("attachments");
        assert!(
            !attachments_dir.exists()
                || std::fs::read_dir(&attachments_dir)
                    .unwrap()
                    .next()
                    .is_none(),
            "cancelled import must not write files into the vault"
        );
        let row_count: i64 = futures::executor::block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    Ok(
                        sqlx::query_scalar("SELECT COUNT(*) FROM session_attachments")
                            .fetch_one(services.db.pool())
                            .await
                            .unwrap(),
                    )
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(row_count, 0);

        cx.update(|cx| app_entity.update(cx, |app, cx| app.resume_writers(cx)));
        let imported = futures::executor::block_on(service.import_bytes(
            session_id,
            "after-resume.txt".into(),
            b"resumed".to_vec(),
        ))
        .unwrap();
        assert_eq!(imported.size, 7);

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn pause_writers_removes_staged_attachment_file_when_cancelled_before_metadata_commit(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault.clone());

        let (staged_tx, staged_rx) = mpsc::channel::<PathBuf>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (import_done_tx, mut import_done_rx) = oneshot::channel();
        let held_service = service.clone();
        let held_session = session_id.clone();
        cx.spawn(async move |_| {
            let result = held_service
                .import_bytes_with_stage_barrier_for_test(
                    held_session,
                    "staged.bin".into(),
                    b"copied-before-pause".to_vec(),
                    staged_tx,
                    release_rx,
                )
                .await;
            let _ = import_done_tx.send(result);
        })
        .detach();
        cx.run_until_parked();

        let staged_path = staged_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("import worker should stage file in vault before barrier");
        assert!(
            staged_path.is_file(),
            "staged file must exist in the vault before pause_writers cancels metadata commit"
        );

        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_done_tx.send(pause.await);
        })
        .detach();
        cx.run_until_parked();

        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            pause_done_rx.try_recv().unwrap().is_none(),
            "pause_writers must not finish before post-copy staged-file cleanup completes"
        );

        release_tx.send(()).unwrap();
        let drain_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pause_result = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if let Some(result) = pause_done_rx.try_recv().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < drain_deadline,
                "timed out waiting for pause_writers to drain post-copy cleanup"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        pause_result.unwrap();
        let import_result = loop {
            cx.run_until_parked();
            if let Some(result) = import_done_rx.try_recv().unwrap() {
                break result;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(import_result.is_err());
        assert!(
            !staged_path.exists(),
            "post-copy pause cancellation must remove the staged vault file"
        );

        let attachments_dir = anlg_fs_sync_core::FsSyncCore::new(vault)
            .resolve_session_dir(session_id.0.as_ref())
            .unwrap()
            .join("attachments");
        assert!(
            !attachments_dir.exists()
                || std::fs::read_dir(&attachments_dir)
                    .unwrap()
                    .next()
                    .is_none(),
            "vault attachments directory must remain empty after post-copy pause cleanup"
        );
        let row_count: i64 = futures::executor::block_on(
            runtime
                .read(CancellationToken::new(), |services| async move {
                    Ok(
                        sqlx::query_scalar("SELECT COUNT(*) FROM session_attachments")
                            .fetch_one(services.db.pool())
                            .await
                            .unwrap(),
                    )
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(row_count, 0);

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn quit_waits_for_an_in_flight_import_to_clean_up_before_the_process_exits(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault);
        let (staged_tx, staged_rx) = mpsc::channel::<PathBuf>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        cx.spawn(async move |_| {
            let _ = service
                .import_bytes_with_stage_barrier_for_test(
                    session_id,
                    "staged.bin".into(),
                    b"written in place".to_vec(),
                    staged_tx,
                    release_rx,
                )
                .await;
        })
        .detach();
        cx.run_until_parked();
        let staged_path = staged_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        cx.update(|cx| app_entity.update(cx, |app, cx| app.request_quit(cx)));
        let held = std::time::Instant::now() + Duration::from_millis(5_500);
        while std::time::Instant::now() < held {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !cx.read(|cx| app_entity.read(cx).drained),
            "quit must not finish while an import is still writing its file"
        );

        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cx.read(|cx| app_entity.read(cx).drained) {
            assert!(std::time::Instant::now() < deadline, "quit never drained");
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !staged_path.exists(),
            "the cancelled import must remove its file before quit exits"
        );
    }

    #[gpui::test]
    fn a_quit_refused_on_a_stalled_import_lets_imports_run_again(cx: &mut gpui::TestAppContext) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault);
        let stalled = service.clone();
        let stalled_session = session_id.clone();
        let (staged_tx, staged_rx) = mpsc::channel::<PathBuf>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        cx.spawn(async move |_| {
            let _ = stalled
                .import_bytes_with_stage_barrier_for_test(
                    stalled_session,
                    "stalled.bin".into(),
                    b"written in place".to_vec(),
                    staged_tx,
                    release_rx,
                )
                .await;
        })
        .detach();
        cx.run_until_parked();
        let staged_path = staged_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        cx.update(|cx| app_entity.update(cx, |app, cx| app.request_quit(cx)));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(11));
        cx.run_until_parked();
        assert!(
            !cx.read(|cx| app_entity.read(cx).closing),
            "a stalled import must refuse the quit"
        );
        let recovered = futures::executor::block_on(service.import_bytes(
            session_id,
            "recovered.txt".into(),
            b"ok".to_vec(),
        ));
        assert!(
            recovered.is_ok(),
            "imports must run again after a refused quit"
        );

        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while staged_path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the import cancelled by the refused quit must remove its file"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn quit_does_not_wait_on_an_import_still_queued_behind_busy_service_slots(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        for _ in 0..4 {
            let _ = runtime
                .service(|services| async move {
                    services.shutdown_requested.cancelled().await;
                    Ok(())
                })
                .unwrap();
        }
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault);
        let (staged_tx, _staged_rx) = mpsc::channel::<PathBuf>();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        cx.spawn(async move |_| {
            let _ = service
                .import_bytes_with_stage_barrier_for_test(
                    session_id,
                    "queued.bin".into(),
                    b"never written".to_vec(),
                    staged_tx,
                    release_rx,
                )
                .await;
        })
        .detach();
        cx.run_until_parked();

        cx.update(|cx| app_entity.update(cx, |app, cx| app.request_quit(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while !cx.read(|cx| app_entity.read(cx).drained) {
            assert!(
                std::time::Instant::now() < deadline,
                "quit waited on an import that never started"
            );
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn pause_writers_fails_recoverably_when_stalled_import_cannot_drain(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            vault,
            app_entity,
        } = start_pause_test_app(cx);
        let service = crate::editor::AttachmentService::new(runtime.clone(), vault.clone());

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let held_service = service.clone();
        let held_session = session_id.clone();
        cx.spawn(async move |_| {
            let _ = held_service
                .import_reader_for_test(
                    held_session,
                    "stalled.bin".into(),
                    Box::new(move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        Ok(Box::new(Cursor::new(b"stalled-source".to_vec())))
                    }),
                )
                .await;
        })
        .detach();
        cx.run_until_parked();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stalled import worker should enter reader");

        let host_effects = cx.read(|cx| Arc::clone(&app_entity.read(cx).host_effects));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let result = crate::product::local::HostEffects::pause_writers(&*host_effects).await;
            let _ = pause_done_tx.send(result);
        })
        .detach();
        cx.run_until_parked();

        assert!(
            cx.read(|cx| app_entity.read(cx).writers_paused),
            "HostCommand::Pause must enter paused state before waiting for import drain"
        );
        cx.executor().advance_clock(Duration::from_secs(11));
        cx.run_until_parked();
        let pause_result = pause_done_rx.try_recv().unwrap().expect(
            "HostCommand::Pause must time out instead of hanging forever on a stalled import",
        );
        assert!(pause_result.is_err());

        assert!(
            !cx.read(|cx| app_entity.read(cx).writers_paused),
            "HostCommand::Pause must automatically clear writers_paused when drain fails"
        );
        let recovered = futures::executor::block_on(service.import_bytes(
            session_id,
            "recovered.txt".into(),
            b"ok".to_vec(),
        ));
        assert!(recovered.is_ok());

        let _ = release_tx.send(());
        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn pause_writers_pauses_and_drains_active_summary_jobs_without_late_writes(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use futures::StreamExt;
        use serde_json::{Value, json};

        struct PausingSummaryProvider {
            started: Mutex<Option<mpsc::Sender<CancellationToken>>>,
        }

        impl crate::meeting::ai::ProviderAdapter for PausingSummaryProvider {
            fn stream(
                &self,
                request: crate::meeting::ai::Request,
            ) -> BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<
                        'static,
                        desktop_runtime::Result<crate::meeting::ai::ProviderEvent>,
                    >,
                >,
            > {
                let cancel = request.cancellation.clone();
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(cancel.clone());
                }
                Box::pin(async move {
                    let stream = futures::stream::once(async move {
                        cancel.cancelled().await;
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "# Late summary that must never save".into(),
                        ))
                    })
                    .boxed();
                    Ok(stream)
                })
            }
        }

        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            app_entity,
            ..
        } = start_pause_test_app(cx);

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(|e| ServiceError::Failed(e.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        sql(
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
            vec![],
        );
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES ('t-pause', ?, ?)",
            vec![json!(&session_id), json!(transcript)],
        );
        sql(
            "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES ('d-pause', ?, 'summary', '', 'Summary', 'prosemirror_json', ?)",
            vec![json!(&session_id), json!(empty_body)],
        );

        let (started_tx, started_rx) = mpsc::channel::<CancellationToken>();
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> =
            Arc::new(PausingSummaryProvider {
                started: Mutex::new(Some(started_tx)),
            });
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        cx.update(|cx| {
            cx.set_global(crate::meeting::ai_view::AiViewServices {
                ai,
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            let jobs = crate::workspace::SummaryJobs::global(cx);
            jobs.update(cx, |jobs, cx| {
                assert!(jobs.start_manual_for_test(
                    runtime.clone(),
                    session_id.clone(),
                    Some(desktop_runtime::DocumentId("d-pause".into())),
                    cx,
                ));
            });
        });

        let token = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.run_until_parked();
                if let Ok(token) = started_rx.try_recv() {
                    break token;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "summary provider should start streaming"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_done_tx.send(pause.await);
        })
        .detach();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pause_result = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if let Some(result) = pause_done_rx.try_recv().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pause_writers should cancel and drain the active summary job"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        pause_result.unwrap();

        assert!(token.is_cancelled());
        cx.update(|cx| {
            let jobs = crate::workspace::SummaryJobs::global(cx);
            assert!(jobs.read(cx).is_paused());
            assert!(!jobs.read(cx).has_job(&session_id));
            jobs.update(cx, |jobs, cx| {
                assert!(
                    !jobs.start_manual_for_test(
                        runtime.clone(),
                        session_id.clone(),
                        Some(desktop_runtime::DocumentId("d-pause".into())),
                        cx,
                    ),
                    "new summary jobs must be refused while writers are paused"
                );
            });
        });
        let rows = sql(
            "SELECT body FROM session_documents WHERE id = 'd-pause'",
            vec![],
        );
        assert_eq!(rows[0]["body"].as_str(), Some(empty_body.as_str()));

        cx.update(|cx| app_entity.update(cx, |app, cx| app.resume_writers(cx)));
        cx.read(|cx| {
            let jobs = crate::workspace::SummaryJobs::try_global(cx).unwrap();
            assert!(!jobs.read(cx).is_paused());
        });

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn pause_writers_during_streaming_brief_rolls_back_partial_preview_and_keeps_brief_retryable(
        cx: &mut gpui::TestAppContext,
    ) {
        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            app_entity,
            ..
        } = start_pause_test_app(cx);

        cx.update(|cx| {
            crate::workspace::NoteView::install_pausing_brief_provider(&runtime, cx);
            let workspace = app_entity.read(cx).workspace.clone();
            workspace.update(cx, |workspace, cx| {
                workspace.open_session(session_id.clone(), cx);
            });
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let memo = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            let ready = cx.read(|cx| {
                let app = app_entity.read(cx);
                app.editor
                    .as_ref()
                    .filter(|editor| {
                        editor.read(cx).init.session_id == session_id
                            && editor.read(cx).is_pristine()
                    })
                    .cloned()
            });
            if let Some(editor) = ready {
                break editor;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for main window memo editor"
            );
            std::thread::sleep(Duration::from_millis(5));
        };

        let note = cx.read(|cx| app_entity.read(cx).workspace.read(cx).note().clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cx.read(|cx| note.read(cx).brief_loaded_for_test()) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the note's model and brief"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.update(|cx| note.update(cx, |note, cx| note.start_test_brief(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while cx.read(|cx| memo.read(cx).is_pristine()) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for partial brief preview to stream"
            );
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_done_tx.send(pause.await);
        })
        .detach();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pause_result = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if let Some(result) = pause_done_rx.try_recv().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pause_writers during streaming brief"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        pause_result.unwrap();

        cx.read(|cx| {
            let editor = memo.read(cx);
            assert!(editor.is_pristine());
            assert!(!editor.is_dirty());
            assert!(
                editor.has_read_only_reason(crate::editor::EditorReadOnlyReason::WritersPaused)
            );
            assert!(
                !editor.has_read_only_reason(crate::editor::EditorReadOnlyReason::BriefGenerating)
            );
        });
        let persisted = futures::executor::block_on(
            runtime
                .open_session(session_id.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(!persisted.note.unwrap().body.contains("Confirm pricing"));

        cx.update(|cx| app_entity.update(cx, |app, cx| app.resume_writers(cx)));
        cx.read(|cx| {
            assert!(memo.read(cx).is_pristine());
            assert!(!memo.read(cx).is_read_only());
            assert!(note.read(cx).brief_available_for_test(cx));
        });

        cx.update(|cx| note.update(cx, |note, cx| note.create_brief_for_test(cx)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            let done = cx.read(|cx| {
                !note.read(cx).brief_generating_for_test()
                    && memo
                        .read(cx)
                        .document_body()
                        .unwrap_or_default()
                        .contains("Confirm final pricing")
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for retried brief to complete after resume"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let flush = cx.update(|cx| memo.update(cx, |editor, _| editor.flush()));
        futures::executor::block_on(flush).unwrap().unwrap();
        let saved = futures::executor::block_on(
            runtime
                .open_session(session_id, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(saved.note.unwrap().body.contains("Confirm final pricing"));

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn opening_an_upcoming_meeting_writes_its_brief_once_and_never_over_typing(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use futures::{StreamExt, channel::mpsc::UnboundedSender};

        use crate::{
            meeting::{
                ai::{AiServices, ProviderAdapter, ProviderEvent, Request},
                ai_view::AiViewServices,
            },
            test_support::wait_until,
        };

        type Calls = Arc<Mutex<Vec<UnboundedSender<desktop_runtime::Result<ProviderEvent>>>>>;
        struct HeldProvider(Calls);
        impl ProviderAdapter for HeldProvider {
            fn stream(
                &self,
                _: Request,
            ) -> futures::future::BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<'static, desktop_runtime::Result<ProviderEvent>>,
                >,
            > {
                let (send, reply) = futures::channel::mpsc::unbounded();
                self.0.lock().unwrap().push(send);
                Box::pin(async move { Ok(reply.boxed()) })
            }
        }

        let PauseTestApp {
            _profile,
            runtime,
            app_entity,
            ..
        } = start_pause_test_app(cx);
        let calls = Calls::default();
        cx.update(|cx| {
            let existing = cx.global::<AiViewServices>().clone();
            let calls = calls.clone();
            let ai = AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider: Arc<dyn ProviderAdapter> = Arc::new(HeldProvider(calls.clone()));
                    Box::pin(async move { Ok(provider) })
                }),
                existing.ai.execute.clone(),
                Arc::new(|_| false),
            )
            .unwrap();
            cx.set_global(AiViewServices {
                ai: Arc::new(ai),
                context: existing.context,
                approvals: existing.approvals,
            });
        });

        let people = r#"[{"name":"Alex Rivera","email":"alex@example.com"}]"#;
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    sqlx::query(
                        "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES
                           ('current_llm_provider', '\"ollama\"'), ('current_llm_model', '\"llama3\"'),
                           ('auto_pre_meeting_brief', 'false')",
                    )
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO sessions (id, title, series_id, event_json, created_at) VALUES
                           ('past', 'Design sync', 'weekly',
                            json_object('recurrence_series_id', 'weekly', 'started_at', '2026-01-05T10:00:00Z'),
                            '2026-01-05T10:00:00Z')",
                    )
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    sqlx::query(
                        "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                         VALUES ('past-summary', 'past', 'summary', 'markdown', 'Alex owns the icon audit')",
                    )
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    for (index, id) in ["first", "second", "third"].into_iter().enumerate() {
                        let start = chrono::Utc::now() + chrono::Duration::days(3 + index as i64);
                        sqlx::query(
                            "INSERT INTO events (id, title, started_at, ended_at, participants_json,
                               recurrence_series_id) VALUES (?, 'Design sync', ?, ?, ?, 'weekly')",
                        )
                        .bind(id)
                        .bind(start.to_rfc3339())
                        .bind((start + chrono::Duration::hours(1)).to_rfc3339())
                        .bind(people)
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                        sqlx::query(
                            "INSERT INTO sessions (id, title, event_id, series_id, event_json)
                             VALUES (?1, 'Design sync', ?1, 'weekly',
                               json_object('recurrence_series_id', 'weekly', 'started_at', ?2))",
                        )
                        .bind(id)
                        .bind(start.to_rfc3339())
                        .execute(services.db.pool())
                        .await
                        .unwrap();
                    }
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let executor = cx.executor();
        let wait =
            |what: &str, cx: &mut gpui::TestAppContext, done: &dyn Fn(&gpui::App) -> bool| {
                wait_until(executor.clone(), what, || {
                    executor.advance_clock(Duration::from_millis(50));
                    cx.read(done)
                })
            };
        let open = |id: &str, cx: &mut gpui::TestAppContext| {
            let id = SessionId(id.into());
            cx.update(|cx| {
                app_entity.update(cx, |app, cx| {
                    app.workspace
                        .update(cx, |workspace, cx| workspace.open_session(id.clone(), cx))
                })
            });
            let shown = |cx: &gpui::App| {
                app_entity
                    .read(cx)
                    .editor
                    .clone()
                    .filter(|editor| editor.read(cx).init.session_id == id)
                    .filter(|editor| editor.read(cx).document_body().is_some())
            };
            wait("the note to open", cx, &|cx| shown(cx).is_some());
            cx.read(shown).unwrap()
        };
        let sent = || calls.lock().unwrap().len();
        let answer = |index: usize| {
            let _ = calls.lock().unwrap()[index].unbounded_send(Ok(ProviderEvent::Text(
                r#"{"opener":"Confirm the icon audit","bullets":["Alex owns it","Colors are open","Agree on a date"]}"#.into(),
            )));
            calls.lock().unwrap()[index].close_channel();
        };
        let preparing = |id: &'static str| {
            move |cx: &gpui::App| {
                crate::workspace::automation_runner::PreparingBrief::contains(id, cx)
            }
        };

        let first = open("first", cx);
        let note = cx.read(|cx| app_entity.read(cx).workspace.read(cx).note().clone());
        wait("the manual brief button", cx, &|cx| {
            note.read(cx).brief_available_for_test(cx)
                && crate::workspace::automation_runner::OpenedMeetings::awaiting_brief(cx)
                    .contains("first")
        });
        assert_eq!(sent(), 0);
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "UPDATE app_settings SET value_json = 'true' WHERE id = 'auto_pre_meeting_brief'",
                    )
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        wait("the first brief to be requested", cx, &|_| sent() == 1);
        cx.read(|cx| assert!(preparing("first")(cx)));

        let second = open("second", cx);
        wait(
            "the second brief to wait its turn",
            cx,
            &preparing("second"),
        );
        assert_eq!(sent(), 1);

        let set_third = |meeting, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                crate::workspace::automation_runner::OpenedMeetings::set(
                    app_entity.entity_id(),
                    meeting,
                    cx,
                )
            })
        };
        set_third(
            Some(crate::workspace::automation_runner::OpenedMeeting::AwaitingBrief("third".into())),
            cx,
        );
        answer(0);
        wait("the second brief to be requested", cx, &|_| sent() == 2);
        cx.read(|cx| assert!(preparing("third")(cx)));
        set_third(None, cx);
        cx.update(|cx| {
            second.update(cx, |editor, cx| editor.apply_template(&["My agenda"], cx));
        });
        wait("typing to stop the second brief", cx, &|cx| {
            !preparing("second")(cx)
        });
        let ten_days = 10 * 24 * 60;
        assert_eq!(
            cx.read(|cx| {
                app_entity
                    .read(cx)
                    .briefs_due_for_test(Duration::from_secs(3600), ten_days)
            }),
            ["third".into()],
            "an edited meeting is not prepared again later"
        );
        answer(1);
        let flush = cx.update(|cx| second.update(cx, |editor, _| editor.flush()));
        cx.run_until_parked();
        futures::executor::block_on(flush).unwrap().unwrap();
        cx.read(|cx| {
            let second = second.read(cx);
            assert!(!second.save_conflict());
            let body = second.document_body().unwrap();
            assert!(body.contains("My agenda") && !body.contains("icon audit"));
        });
        drop((first, second));

        let first = open("first", cx);
        wait("the first brief in the note", cx, &|cx| {
            first
                .read(cx)
                .document_body()
                .unwrap()
                .contains("icon audit")
        });
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "UPDATE session_documents SET body = '{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}',
                           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 second')
                         WHERE session_id = 'first' AND kind = 'note'",
                    )
                    .execute(services.db.pool())
                    .await
                    .unwrap();
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(|cx| {
            app_entity.update(cx, |app, cx| {
                app.refresh_brief_after_account_or_client(true, cx)
            })
        });
        let third = open("third", cx);
        wait("the third brief to be requested", cx, &|_| sent() == 3);
        answer(2);
        wait("the third brief in the note", cx, &|cx| {
            third
                .read(cx)
                .document_body()
                .unwrap()
                .contains("icon audit")
        });
        let first = open("first", cx);
        wait("the emptied note to be left alone", cx, &|cx| {
            first.read(cx).is_pristine()
                && crate::workspace::automation_runner::OpenedMeetings::awaiting_brief(cx)
                    .contains("first")
                && !preparing("first")(cx)
        });
        assert_eq!(sent(), 3);

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    #[gpui::test]
    fn pause_writers_cancels_and_gates_chat_writes_with_queued_summary(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Mutex;

        use futures::StreamExt;
        use serde_json::{Value, json};

        struct GatedChatProvider {
            started: Mutex<Option<mpsc::Sender<CancellationToken>>>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }

        impl crate::meeting::ai::ProviderAdapter for GatedChatProvider {
            fn stream(
                &self,
                request: crate::meeting::ai::Request,
            ) -> BoxFuture<
                'static,
                desktop_runtime::Result<
                    futures::stream::BoxStream<
                        'static,
                        desktop_runtime::Result<crate::meeting::ai::ProviderEvent>,
                    >,
                >,
            > {
                let cancel = request.cancellation.clone();
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(cancel);
                }
                let release = self.release.lock().unwrap().take();
                Box::pin(async move {
                    let stream = futures::stream::once(async move {
                        if let Some(release) = release {
                            let _ = release.await;
                        }
                        Ok(crate::meeting::ai::ProviderEvent::Text(
                            "Late chat reply that must never persist while paused".into(),
                        ))
                    })
                    .boxed();
                    Ok(stream)
                })
            }
        }

        let PauseTestApp {
            _profile,
            runtime,
            session_id,
            app_entity,
            ..
        } = start_pause_test_app(cx);

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), params)
                            .await
                            .map_err(|e| ServiceError::Failed(e.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let transcript = json!(
            "We agreed to ship the pricing page next week after legal review. "
                .repeat(4)
                .split_whitespace()
                .enumerate()
                .map(|(index, word)| {
                    json!({
                        "id": format!("w-{index}"),
                        "text": word,
                        "start_ms": index as i64 * 100,
                        "end_ms": index as i64 * 100 + 80,
                        "channel": 0,
                    })
                })
                .collect::<Vec<_>>()
        )
        .to_string();
        let empty_body = json!({"type": "doc", "content": []}).to_string();
        sql(
            "INSERT OR REPLACE INTO app_settings(id,value_json) VALUES ('current_llm_provider','\"openai\"'),('current_llm_model','\"gpt-5\"')",
            vec![],
        );
        sql(
            "INSERT INTO transcripts(id,session_id,words_json) VALUES ('t-chat-pause', ?, ?)",
            vec![json!(&session_id), json!(transcript)],
        );
        sql(
            "INSERT INTO session_documents(id,session_id,kind,template_id,title,body_format,body) VALUES ('d-chat-pause', ?, 'summary', '', 'Summary', 'prosemirror_json', ?)",
            vec![json!(&session_id), json!(empty_body)],
        );

        let (started_tx, started_rx) = mpsc::channel::<CancellationToken>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let provider: Arc<dyn crate::meeting::ai::ProviderAdapter> = Arc::new(GatedChatProvider {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let ai = Arc::new(
            crate::meeting::ai::AiServices::new(
                runtime.clone(),
                Arc::new(move |_| {
                    let provider = provider.clone();
                    Box::pin(async move { Ok(provider) })
                }),
                Arc::new(|_, _, _| Box::pin(async { Ok(Value::Null) })),
                Arc::new(|_| false),
            )
            .unwrap(),
        );
        let chat = ai
            .chat(session_id.clone(), session_id.0.clone())
            .expect("chat session");
        let chat_reply = chat
            .queue_send(
                crate::meeting::ai::Message {
                    id: "u-pause-1".into(),
                    role: crate::meeting::ai::Role::User,
                    parts: vec![crate::meeting::ai::Part::Text {
                        text: "Summarize pricing".into(),
                    }],
                },
                Vec::new(),
                None,
                Arc::new(|_| {}),
            )
            .expect("queue chat");
        let chat_cancel = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("chat provider should start streaming");

        cx.update(|cx| {
            cx.set_global(crate::meeting::ai_view::AiViewServices {
                ai: ai.clone(),
                context: crate::meeting::context::resolver(runtime.clone()),
                approvals: crate::meeting::tools::Approvals::default(),
            });
            let jobs = crate::workspace::SummaryJobs::global(cx);
            jobs.update(cx, |jobs, cx| {
                assert!(jobs.start_manual_for_test(
                    runtime.clone(),
                    session_id.clone(),
                    Some(desktop_runtime::DocumentId("d-chat-pause".into())),
                    cx,
                ));
            });
        });

        let pause = cx.update(|cx| app_entity.update(cx, |app, cx| app.pause_writers(cx)));
        let (pause_done_tx, mut pause_done_rx) = oneshot::channel();
        cx.spawn(async move |_| {
            let _ = pause_done_tx.send(pause.await);
        })
        .detach();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pause_result = loop {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.run_until_parked();
            if let Some(result) = pause_done_rx.try_recv().unwrap() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pause_writers should cancel active chat and drain without stalling on queued summary"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        pause_result.unwrap();
        assert!(chat_cancel.is_cancelled());

        assert!(matches!(
            chat.queue_send(
                crate::meeting::ai::Message {
                    id: "u-pause-2".into(),
                    role: crate::meeting::ai::Role::User,
                    parts: vec![crate::meeting::ai::Part::Text {
                        text: "Blocked while paused".into(),
                    }],
                },
                Vec::new(),
                None,
                Arc::new(|_| {}),
            ),
            Err(ServiceError::Busy)
        ));
        let _ = release_tx.send(());
        let reply_result = futures::executor::block_on(chat_reply).unwrap();
        assert!(matches!(reply_result, Err(ServiceError::Cancelled)));
        let assistant_rows = sql(
            "SELECT id FROM chat_messages WHERE chat_group_id = ? AND role = 'assistant'",
            vec![json!(&session_id)],
        );
        assert!(
            assistant_rows.is_empty(),
            "paused chat stream must never persist an assistant message after pause_writers"
        );

        cx.update(|cx| app_entity.update(cx, |app, cx| app.resume_writers(cx)));
        let resumed_reply = chat
            .queue_send(
                crate::meeting::ai::Message {
                    id: "u-pause-3".into(),
                    role: crate::meeting::ai::Role::User,
                    parts: vec![crate::meeting::ai::Part::Text {
                        text: "After resume".into(),
                    }],
                },
                Vec::new(),
                None,
                Arc::new(|_| {}),
            )
            .expect("chat should accept sends after resume_writers");
        assert!(futures::executor::block_on(resumed_reply).unwrap().is_ok());

        let _ = futures::executor::block_on(runtime.shutdown());
    }

    fn install_capture(
        app: &PauseTestApp,
        gates: impl IntoIterator<Item = oneshot::Receiver<()>>,
        cx: &mut gpui::TestAppContext,
    ) -> CaptureService {
        let gates: std::collections::VecDeque<_> = gates.into_iter().collect();
        let gates = std::sync::Mutex::new(gates);
        let resolver: crate::meeting::capture::StartResolver = Arc::new(move |session| {
            let gate = gates.lock().unwrap().pop_front();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.await
                        .map_err(|_| desktop_runtime::ServiceError::Closed)?;
                }
                Ok(crate::meeting::capture::CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: crate::meeting::model::Retention::Forever,
                    memo: String::new(),
                    recovery: None,
                    setup: None,
                    substituted: None,
                })
            })
        });
        let capture = CaptureService::spawn(
            app.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(ProfileStorage {
                root: app._profile.path().to_path_buf(),
                vault: app.vault.clone(),
            }),
            resolver,
        )
        .unwrap();
        cx.update(|cx| {
            app.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<MeetingServices>().capture = capture.clone();
        });
        capture
    }

    fn settled(capture: &CaptureService) -> (Phase, Option<SessionId>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let update = capture.take_update(u64::MAX);
            if update.phase != Phase::Loading || std::time::Instant::now() >= deadline {
                return (update.phase, update.session);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    mod recording_reminders {
        use super::*;
        use crate::meeting::automation::{Installed, Signal, apps::MicApp, tests::Recorder};
        use crate::test_support::wait_until;
        use futures::executor::block_on;
        use gpui::{TestAppContext, VisualTestContext};

        fn setup(
            cx: &mut TestAppContext,
        ) -> (
            PauseTestApp,
            CaptureService,
            Arc<Recorder>,
            VisualTestContext,
        ) {
            let platform = Arc::new(Recorder::default());
            cx.update(|cx| cx.set_global(Installed(platform.clone())));
            let app = start_pause_test_app(cx);
            let capture = install_capture(&app, None, cx);
            block_on(app.runtime.submit(|services| async move {
                services.executor.execute("INSERT INTO app_settings (id, value_json) VALUES ('mic_active_threshold', '1')".into(), vec![])
                    .await.map_err(crate::meeting::model::failure)
            }).unwrap().receive()).unwrap();
            let window = cx.read(|cx| app.app_entity.read(cx).window);
            let mut visual = VisualTestContext::from_window(window, cx);
            visual.deactivate_window();
            visual.update(|window, cx| {
                window.activate_window();
                app.app_entity.update(cx, |view, cx| {
                    view.leave_product(Route::Session(app.session_id.clone()), cx)
                });
            });
            wait_until(
                cx.executor(),
                "the open note and detection threshold",
                || {
                    cx.executor().advance_clock(Duration::from_millis(50));
                    cx.read(|cx| {
                        let view = app.app_entity.read(cx);
                        view.main_window_active
                            && view.automation.read(cx).prefs().detection().threshold
                                == Duration::from_secs(1)
                            && view.workspace.read(cx).visible_session(cx).as_ref()
                                == Some(&app.session_id)
                            && lock::note_access(&app.session_id, cx) == lock::NoteAccess::Open
                            && !lock::is_gated(cx)
                    })
                },
            );
            (app, capture, platform, visual)
        }

        fn detect(platform: &Recorder, id: &str, cx: &TestAppContext) -> MicApp {
            let app = MicApp::new(id, "Zoom");
            platform.send(Signal::MicStarted(vec![app.clone()]));
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            app
        }

        #[track_caller]
        fn gauge(visual: &mut VisualTestContext) {
            wait_until(visual.executor(), "record countdown", || {
                visual.debug_bounds("record-countdown").is_some()
            });
        }

        #[gpui::test]
        fn the_five_second_gauge_replaces_the_os_prompt_and_records_only_the_open_note(
            cx: &mut TestAppContext,
        ) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            detect(&platform, "zoom", cx);
            gauge(&mut visual);
            detect(&platform, "helper", cx);
            cx.executor().advance_clock(Duration::from_millis(3999));
            assert_eq!(settled(&capture), (Phase::Idle, None));
            cx.executor().advance_clock(Duration::from_millis(101));
            wait_until(cx.executor(), "recording the open note", || {
                capture.is_active(&app.session_id)
            });
            assert_eq!(
                settled(&capture),
                (Phase::Listening, Some(app.session_id.clone()))
            );
            assert!(platform.shown.lock().unwrap().is_empty());
            stop_and_settle(&capture);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn opting_out_disarms_the_gauge_and_restores_the_call_prompt(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            let mic = detect(&platform, "zoom", cx);
            gauge(&mut visual);
            block_on(app.runtime.submit(|services| async move {
                services.executor.execute("INSERT INTO app_settings (id, value_json) VALUES ('auto_start_open_note', 'false')".into(), vec![])
                    .await.map_err(crate::meeting::model::failure)
            }).unwrap().receive()).unwrap();
            wait_until(cx.executor(), "dismissed recording countdown", || {
                visual.debug_bounds("record-countdown").is_none()
            });
            platform.send(Signal::MicStopped(vec![mic]));
            detect(&platform, "meet", cx);
            wait_until(cx.executor(), "ask-only call prompt", || {
                !platform.shown.lock().unwrap().is_empty()
            });
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn open_meeting_on_a_reminder_only_opens_its_link_even_while_recording(
            cx: &mut TestAppContext,
        ) {
            use crate::{meeting::automation::Request, platform::notifications::Action};

            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, _visual) = setup(cx);
            let automation = cx.read(|cx| app.app_entity.read(cx).automation.clone());
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let _requests = cx.update(|cx| {
                let requests = requests.clone();
                cx.subscribe(&automation, move |_, request: &Request, _| {
                    requests.lock().unwrap().push(format!("{request:?}"));
                })
            });
            let start = (chrono::Utc::now() + chrono::TimeDelta::minutes(4)).to_rfc3339();
            block_on(app.runtime.submit(move |services| async move {
                for id in ["ev-open", "ev-join", "ev-next"] {
                    services.executor.execute(
                        format!(
                            "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json, meeting_link) \
                             VALUES ('{id}', 'Standup', '{start}', '', 0, '[]', 'https://meet.example.test/{id}')"
                        ),
                        vec![],
                    ).await.map_err(crate::meeting::model::failure)?;
                }
                Ok(())
            }).unwrap().receive()).unwrap();
            wait_until(cx.executor(), "the reminders", || {
                cx.executor().advance_clock(Duration::from_secs(1));
                platform.shown.lock().unwrap().len() == 3
            });
            let press = |event: &str, action| {
                let shown = platform.shown.lock().unwrap();
                let key = shown
                    .iter()
                    .filter_map(|notification| notification.key.clone())
                    .find(|key| key.contains(event))
                    .unwrap();
                platform.send(Signal::Notification(key, action));
            };
            let notes = || {
                let count = app.runtime.submit(|services| async move {
                    services
                        .executor
                        .execute("SELECT id FROM sessions".into(), vec![])
                        .await
                        .map(|rows| rows.len())
                        .map_err(crate::meeting::model::failure)
                });
                block_on(count.unwrap().receive()).unwrap()
            };
            let settle = |cx: &mut TestAppContext| {
                block_on(app.runtime.flush().unwrap().receive()).unwrap();
                cx.run_until_parked();
                block_on(capture.stop_sessions(Vec::new()).unwrap())
                    .unwrap()
                    .unwrap();
            };
            let before = notes();

            press("ev-open", Action::Option(1));
            press("ev-open", Action::Option(0));
            press("ev-open", Action::Option(0));
            wait_until(cx.executor(), "the meeting link", || {
                !platform.opened.lock().unwrap().is_empty()
            });
            settle(cx);
            assert_eq!(
                *platform.opened.lock().unwrap(),
                ["https://meet.example.test/ev-open"]
            );
            assert!(requests.lock().unwrap().is_empty());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            assert_eq!(notes(), before);

            press("ev-join", Action::Accept);
            wait_until(cx.executor(), "join and record", || {
                platform.opened.lock().unwrap().len() == 2
                    && capture.take_update(u64::MAX).phase == Phase::Listening
            });
            let recording = capture.active_capture();
            assert!(recording.is_some());
            requests.lock().unwrap().clear();
            let before = notes();

            press("ev-next", Action::Option(0));
            press("ev-next", Action::Option(0));
            wait_until(cx.executor(), "the next meeting link", || {
                platform.opened.lock().unwrap().len() > 2
            });
            settle(cx);
            assert_eq!(
                platform.opened.lock().unwrap()[1..],
                [
                    "https://meet.example.test/ev-join",
                    "https://meet.example.test/ev-next"
                ]
            );
            assert!(requests.lock().unwrap().is_empty());
            assert_eq!(settled(&capture).0, Phase::Listening);
            assert_eq!(capture.active_capture(), recording);
            assert_eq!(notes(), before);
            stop_and_settle(&capture);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn a_meeting_clicked_before_a_lock_opens_its_note_without_recording(
            cx: &mut TestAppContext,
        ) {
            use crate::platform::{
                notifications::Action,
                tray::{ScheduleEvent, TrayAction},
            };

            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Lock {
                BeforeClick,
                WhileOpening,
                AndUnlockWhileOpening,
            }

            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            for (reminder, at) in [false, true].into_iter().flat_map(|reminder| {
                [
                    Lock::BeforeClick,
                    Lock::WhileOpening,
                    Lock::AndUnlockWhileOpening,
                ]
                .map(|at| (reminder, at))
            }) {
                let (app, capture, platform, mut visual) = setup(cx);
                let start = (chrono::Utc::now() + chrono::TimeDelta::minutes(4)).to_rfc3339();
                block_on(app.runtime.submit(move |services| async move {
                    services.executor.execute(
                        format!(
                            "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json, meeting_link) \
                             VALUES ('ev-lock', 'Standup', '{start}', '', 0, '[]', 'https://meet.example.test/ev-lock')"
                        ),
                        vec![],
                    ).await.map_err(crate::meeting::model::failure)
                }).unwrap().receive()).unwrap();
                wait_until(cx.executor(), "the reminder", || {
                    cx.executor().advance_clock(Duration::from_secs(1));
                    platform.shown.lock().unwrap().len() == 1
                });
                let approve = cx.update(lock::lock_for_test);
                let set_locked = |locked: bool, cx: &mut TestAppContext| {
                    cx.run_until_parked();
                    approve.store(!locked, std::sync::atomic::Ordering::SeqCst);
                    cx.update(|cx| match locked {
                        true => lock::lock_app(cx),
                        false => lock::unlock_app(cx).detach(),
                    });
                    cx.run_until_parked();
                    assert_eq!(cx.read(lock::app_locked), locked, "{reminder} {at:?}");
                };
                set_locked(false, cx);
                let (release, gate) = oneshot::channel::<()>();
                let _held = app
                    .runtime
                    .submit(move |_| async move {
                        let _ = gate.await;
                        Ok(())
                    })
                    .unwrap();
                if at == Lock::BeforeClick {
                    set_locked(true, cx);
                }
                if reminder {
                    let key = platform.shown.lock().unwrap()[0].key.clone().unwrap();
                    platform.send(Signal::Notification(key, Action::Accept));
                } else {
                    visual.update(|window, cx| {
                        app.app_entity.update(cx, |view, cx| {
                            view.lifecycle.schedule = [ScheduleEvent {
                                id: "ev-lock".into(),
                                title: "Standup".into(),
                                meeting_link: None,
                                starts_at_ms: 0.,
                                ends_at_ms: None,
                                day_start_ms: 0.,
                                previous_day_start_ms: 0.,
                                time_label: "".into(),
                            }]
                            .into();
                            view.lifecycle_action(TrayAction::Agenda("ev-lock".into()), window, cx)
                        })
                    });
                }
                if at != Lock::BeforeClick {
                    set_locked(true, cx);
                }
                if at == Lock::AndUnlockWhileOpening {
                    set_locked(false, cx);
                }
                release.send(()).unwrap();
                wait_until(cx.executor(), "the meeting's note", || {
                    cx.read(|cx| {
                        let workspace = app.app_entity.read(cx).workspace.read(cx);
                        !matches!(workspace.current_route(), Route::Session(id) if id == app.session_id)
                    })
                });
                let records = at == Lock::BeforeClick;
                if records {
                    wait_until(cx.executor(), "the recording", || {
                        capture.take_update(u64::MAX).phase == Phase::Listening
                    });
                }
                block_on(capture.devices().unwrap()).unwrap().unwrap();
                assert_eq!(
                    capture.active_capture().is_some(),
                    records,
                    "{reminder} {at:?}"
                );
                if at == Lock::WhileOpening {
                    set_locked(false, cx);
                }
                assert_eq!(
                    cx.read(|cx| toasts::message(RECORDING_MISSED, cx)),
                    (!records).then(|| LOCKED_BEFORE_RECORDING.to_string()),
                    "{reminder} {at:?}"
                );
                assert_eq!(settled(&capture).0 == Phase::Listening, records);
                if !records {
                    cx.update(|cx| app.app_entity.update(cx, |view, cx| view.new_recording(cx)));
                    wait_until(cx.executor(), "the next recording", || {
                        capture.take_update(u64::MAX).phase == Phase::Listening
                    });
                    assert!(!cx.read(|cx| toasts::is_showing(RECORDING_MISSED, cx)));
                }
                stop_and_settle(&capture);
                block_on(app.runtime.shutdown()).unwrap();
            }
        }

        #[gpui::test]
        fn an_unreadable_event_title_does_not_silence_other_reminders(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, _, platform, _) = setup(cx);
            let execute = |sql: &str| {
                block_on(app.runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
            };
            let shows = |expected: &[&str]| {
                wait_until(cx.executor(), "the reminders", || {
                    cx.executor().advance_clock(Duration::from_secs(1));
                    let shown = platform.shown.lock().unwrap();
                    let titles = shown.iter().map(|shown| &*shown.title);
                    titles.eq(expected.iter().copied())
                });
            };
            execute(
                "INSERT INTO events(id,title,started_at)
                 SELECT value,CAST(value || iif(value='Planning',x'20ff','') AS TEXT),
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','+4 minutes')
                 FROM json_each('[\"Planning\",\"Standup\"]')",
            );
            shows(&["Standup"]);
            execute("UPDATE events SET title='Planning 회의' WHERE id='Planning'");
            shows(&["Standup", "Planning 회의"]);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn an_unreadable_meeting_link_does_not_silence_other_reminders(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, _, platform, _) = setup(cx);
            let execute = |sql: &str| {
                block_on(app.runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap()
            };
            let shows = |expected: &[&str]| {
                wait_until(cx.executor(), "the reminders", || {
                    cx.executor().advance_clock(Duration::from_secs(1));
                    let shown = platform.shown.lock().unwrap();
                    let titles = shown.iter().map(|shown| &*shown.title);
                    titles.eq(expected.iter().copied())
                });
            };
            execute(
                "INSERT INTO events(id,title,meeting_link,started_at)
                 SELECT value,value,
                     CAST('https://meet.example/' || iif(value='Planning',x'ff','') AS TEXT),
                     strftime('%Y-%m-%dT%H:%M:%SZ','now','+4 minutes')
                 FROM json_each('[\"Planning\",\"Standup\"]')",
            );
            shows(&["Standup"]);
            execute(
                "UPDATE events SET meeting_link='https://meet.example/Planning' WHERE id='Planning'",
            );
            shows(&["Standup", "Planning"]);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn clicking_the_gauge_starts_now_and_does_not_restart_after_stop(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            let mic = detect(&platform, "zoom", cx);
            gauge(&mut visual);
            let button = visual.debug_bounds("record-countdown").unwrap();
            visual.simulate_click(button.center(), Default::default());
            wait_until(cx.executor(), "immediate start", || {
                capture.is_active(&app.session_id)
            });
            assert_eq!(settled(&capture).0, Phase::Listening);
            stop_and_settle(&capture);
            platform.send(Signal::MicStopped(vec![mic]));
            detect(&platform, "meet", cx);
            cx.executor().advance_clock(Duration::from_secs(6));
            assert_ne!(settled(&capture).0, Phase::Listening);
            assert!(visual.debug_bounds("record-countdown").is_none());
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn a_lock_cancels_a_clicked_gauge_but_not_one_that_ran_out(cx: &mut TestAppContext) {
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Start {
                JustClicked,
                Clicked,
                RanOut,
            }

            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            for start in [Start::JustClicked, Start::Clicked, Start::RanOut] {
                let (app, _, platform, mut visual) = setup(cx);
                let (release, gate) = oneshot::channel::<()>();
                let capture = install_capture(&app, [gate], cx);
                detect(&platform, "zoom", cx);
                gauge(&mut visual);
                if start == Start::RanOut {
                    cx.executor().advance_clock(Duration::from_millis(5100));
                } else {
                    let key = cx.read(|cx| {
                        let view = app.app_entity.read(cx);
                        view.recording_reminder.key().unwrap()
                    });
                    assert!(visual.update(|window, cx| toasts::trigger_action(&key, window, cx)));
                }
                if start != Start::JustClicked {
                    wait_until(cx.executor(), "the gauge's start", || {
                        capture.take_update(u64::MAX).phase == Phase::Loading
                    });
                }
                let approve = cx.update(lock::lock_for_test);
                cx.run_until_parked();
                assert!(cx.read(lock::app_locked));
                let _ = release.send(());
                let records = start == Start::RanOut;
                if records {
                    wait_until(cx.executor(), "the recording", || {
                        capture.take_update(u64::MAX).phase == Phase::Listening
                    });
                }
                cx.executor().advance_clock(Duration::from_secs(6));
                block_on(capture.devices().unwrap()).unwrap().unwrap();
                assert_eq!(capture.active_capture().is_some(), records, "{start:?}");
                approve.store(true, Ordering::SeqCst);
                cx.update(|cx| lock::unlock_app(cx).detach());
                cx.run_until_parked();
                block_on(capture.devices().unwrap()).unwrap().unwrap();
                assert_eq!(capture.active_capture().is_some(), records, "{start:?}");
                assert_eq!(
                    cx.read(|cx| toasts::message(RECORDING_MISSED, cx)),
                    (!records).then(|| LOCKED_BEFORE_RECORDING.to_string()),
                    "{start:?}"
                );
                if records {
                    stop_and_settle(&capture);
                }
                block_on(app.runtime.shutdown()).unwrap();
            }
        }

        #[gpui::test]
        fn a_lock_cancels_a_click_that_outlives_the_countdowns_failed_start(
            cx: &mut TestAppContext,
        ) {
            use crate::platform::tray::{ScheduleEvent, TrayAction};

            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, _, platform, mut visual) = setup(cx);
            let (fail_first, first) = oneshot::channel();
            let (release_second, second) = oneshot::channel();
            let capture = install_capture(&app, [first, second], cx);
            let id = app.session_id.clone();
            block_on(app.runtime.submit(move |services| async move {
                for sql in [
                    "INSERT INTO events(id, title, started_at, ended_at, is_all_day, participants_json) \
                     VALUES ('ev-open', 'Standup', '2026-12-13T01:00:00Z', '', 0, '[]')".to_string(),
                    format!("UPDATE sessions SET event_id = 'ev-open' WHERE id = '{}'", id.0),
                ] {
                    services.executor.execute(sql, vec![]).await.map_err(crate::meeting::model::failure)?;
                }
                Ok(())
            }).unwrap().receive()).unwrap();
            detect(&platform, "zoom", cx);
            gauge(&mut visual);
            cx.executor().advance_clock(Duration::from_millis(5100));
            let loading = || {
                let update = capture.take_update(u64::MAX);
                update.phase == Phase::Loading && update.session.as_ref() == Some(&app.session_id)
            };
            wait_until(cx.executor(), "the countdown's start", loading);
            let approve = cx.update(lock::lock_for_test);
            cx.run_until_parked();
            approve.store(true, Ordering::SeqCst);
            cx.update(|cx| lock::unlock_app(cx).detach());
            cx.run_until_parked();
            assert!(!cx.read(lock::app_locked));
            let pending =
                |cx: &TestAppContext| cx.read(|cx| app.app_entity.read(cx).pending_starts.len());
            let before = pending(cx);
            visual.update(|window, cx| {
                app.app_entity.update(cx, |view, cx| {
                    view.lifecycle.schedule = [ScheduleEvent {
                        id: "ev-open".into(),
                        title: "Standup".into(),
                        meeting_link: None,
                        starts_at_ms: 0.,
                        ends_at_ms: None,
                        day_start_ms: 0.,
                        previous_day_start_ms: 0.,
                        time_label: "".into(),
                    }]
                    .into();
                    view.lifecycle_action(TrayAction::Agenda("ev-open".into()), window, cx)
                })
            });
            wait_until(cx.executor(), "the click's start", || {
                pending(cx) == before + 1
            });
            drop::<oneshot::Sender<()>>(fail_first);
            wait_until(cx.executor(), "the failed start", || {
                pending(cx) == before && loading()
            });
            approve.store(false, Ordering::SeqCst);
            cx.update(lock::lock_app);
            cx.run_until_parked();
            assert!(cx.read(lock::app_locked));
            release_second.send(()).unwrap();
            block_on(capture.devices().unwrap()).unwrap().unwrap();
            assert!(capture.active_capture().is_none());
            assert_eq!(
                cx.read(|cx| toasts::message(RECORDING_MISSED, cx)),
                Some(LOCKED_BEFORE_RECORDING.to_string())
            );
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn starting_elsewhere_cancels_the_gauge_and_blocks_new_ones(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            let other = later_note(&app);
            let mic = detect(&platform, "zoom", cx);
            gauge(&mut visual);
            visual.update(|window, cx| {
                app.app_entity.update(cx, |view, cx| {
                    view.open_meeting(
                        MeetingIntent::Start {
                            session_id: other.clone(),
                        },
                        window,
                        cx,
                    )
                });
            });
            wait_until(cx.executor(), "manual recording", || {
                capture.is_active(&other)
            });
            platform.send(Signal::MicStopped(vec![mic]));
            detect(&platform, "meet", cx);
            cx.executor().advance_clock(Duration::from_secs(1));
            assert!(visual.debug_bounds("record-countdown").is_none());
            cx.executor().advance_clock(Duration::from_secs(5));
            assert_eq!(settled(&capture), (Phase::Listening, Some(other)));
            stop_and_settle(&capture);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn creating_a_note_immediately_disarms_the_previous_notes_gauge(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            detect(&platform, "zoom", cx);
            gauge(&mut visual);
            let workspace = cx.read(|cx| app.app_entity.read(cx).workspace.clone());
            workspace.update(cx, |workspace, cx| {
                workspace.create_note(false, None, "".into(), cx);
                assert!(workspace.visible_session(cx).is_none());
            });
            cx.run_until_parked();
            assert!(visual.debug_bounds("record-countdown").is_none());
            cx.executor().advance_clock(Duration::from_secs(6));
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn native_menus_disarm_the_gauge_and_block_new_countdowns(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            let mic = detect(&platform, "zoom", cx);
            gauge(&mut visual);
            let menu = cx.update(crate::platform::context_menu::NativeMenu::begin);
            cx.run_until_parked();
            assert!(visual.debug_bounds("record-countdown").is_none());
            platform.send(Signal::MicStopped(vec![mic]));
            let mic = detect(&platform, "meet", cx);
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            assert!(platform.shown.lock().unwrap().is_empty());
            drop(menu);
            platform.send(Signal::MicStopped(vec![mic]));
            detect(&platform, "teams", cx);
            gauge(&mut visual);
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn an_export_overlay_blocking_cancel_disarms_the_recording_gauge(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            detect(&platform, "zoom", cx);
            gauge(&mut visual);
            visual.update(|window, cx| {
                let note = app.app_entity.read(cx).workspace.read(cx).note().clone();
                note.update(cx, |note, cx| note.open_export(window, cx));
            });
            cx.executor().advance_clock(Duration::from_secs(1));
            assert!(visual.debug_bounds("record-countdown").is_none());
            cx.executor().advance_clock(Duration::from_secs(5));
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn settings_keeps_the_ask_only_prompt_instead_of_auto_recording(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            visual.update(|window, cx| {
                app.app_entity.update(cx, |view, cx| {
                    view.open_product(ProductRoute::Settings, window, cx)
                });
            });
            detect(&platform, "zoom", cx);
            wait_until(cx.executor(), "ask-only call prompt", || {
                !platform.shown.lock().unwrap().is_empty()
            });
            detect(&platform, "helper", cx);
            cx.executor().advance_clock(Duration::from_secs(6));
            assert_eq!(platform.shown.lock().unwrap().len(), 1);
            assert!(visual.debug_bounds("record-countdown").is_none());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn locking_the_app_disarms_a_visible_recording_gauge(cx: &mut TestAppContext) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            detect(&platform, "zoom", cx);
            gauge(&mut visual);
            cx.update(|cx| {
                lock::lock_for_test(cx);
                lock::lock_app(cx);
            });
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }

        #[gpui::test]
        fn losing_the_mic_screen_or_note_cancels_and_cancel_silences_later_calls(
            cx: &mut TestAppContext,
        ) {
            let _lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
            let (app, capture, platform, mut visual) = setup(cx);
            let mic = detect(&platform, "zoom", cx);
            gauge(&mut visual);
            platform.send(Signal::MicStopped(vec![mic]));
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            let mic = detect(&platform, "meet", cx);
            gauge(&mut visual);
            platform.locked.store(true, Ordering::Relaxed);
            cx.executor().advance_clock(Duration::from_secs(1));
            assert!(visual.debug_bounds("record-countdown").is_none());
            platform.locked.store(false, Ordering::Relaxed);
            platform.send(Signal::MicStopped(vec![mic]));
            let mic = detect(&platform, "teams", cx);
            gauge(&mut visual);
            app.app_entity
                .update(cx, |view, cx| view.leave_product(Route::Home, cx));
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            platform.send(Signal::MicStopped(vec![mic]));
            app.app_entity.update(cx, |view, cx| {
                view.leave_product(Route::Session(app.session_id.clone()), cx)
            });
            wait_until(cx.executor(), "return to the meeting", || {
                cx.read(|cx| {
                    app.app_entity
                        .read(cx)
                        .workspace
                        .read(cx)
                        .visible_session(cx)
                        .as_ref()
                        == Some(&app.session_id)
                })
            });
            let mic = detect(&platform, "webex", cx);
            gauge(&mut visual);
            let button = visual.debug_bounds("cancel-countdown").unwrap();
            visual.simulate_click(button.center(), Default::default());
            platform.send(Signal::MicStopped(vec![mic]));
            detect(&platform, "zoom-helper", cx);
            cx.executor().advance_clock(Duration::from_secs(6));
            assert!(visual.debug_bounds("record-countdown").is_none());
            assert!(platform.shown.lock().unwrap().is_empty());
            assert_eq!(settled(&capture), (Phase::Idle, None));
            block_on(app.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_meeting_or_leaving_the_window_cancels_the_update_restart_countdown(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{application::toasts::is_showing, test_support::wait_until};
        use futures::executor::block_on;

        let _capture_lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let capture = install_capture(&app, None, cx);
        block_on(
            app.runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO app_settings (id, value_json) VALUES ('restart_for_updates', 'true')".into(),
                            vec![],
                        )
                        .await
                        .map_err(crate::meeting::model::failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let window = cx.read(|cx| app.app_entity.read(cx).window);
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.update(|window, _| window.activate_window());
        let ready = "desktop-update:9.9.9:ready";
        let failed = format!(
            "Failed to install update: {}",
            crate::platform::updater::NativeInstaller::current().unwrap_err()
        );
        let wait = |seconds: u64, visual: &mut gpui::VisualTestContext| {
            for _ in 0..seconds * 2 {
                visual.executor().advance_clock(Duration::from_millis(500));
                visual.run_until_parked();
            }
        };
        let counting = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            visual.debug_bounds("record-countdown").is_some()
        };
        let restarted = |visual: &mut gpui::VisualTestContext| {
            visual.read(|cx| is_showing(&failed, cx) || app.app_entity.read(cx).update_installing())
        };
        let live = |visual: &mut gpui::VisualTestContext| {
            visual.update(|_, cx| {
                app.app_entity.update(cx, |app, cx| {
                    app.native_tick(cx);
                    app.meeting_live()
                })
            })
        };

        wait_until(visual.executor(), "the restart opt-in", || {
            visual.executor().advance_clock(Duration::from_millis(50));
            visual.read(|cx| app.app_entity.read(cx).notifications.restart_for_updates())
        });
        visual.update(|_, cx| {
            app.app_entity
                .update(cx, |app, cx| app.show_ready_update("9.9.9", cx))
        });
        wait_until(visual.executor(), "the countdown", || {
            visual.executor().advance_clock(Duration::from_millis(50));
            visual.read(|cx| is_showing(ready, cx))
        });
        assert!(counting(&mut visual));
        wait(20, &mut visual);

        block_on(capture.start(app.session_id.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture).0, Phase::Listening);
        assert!(live(&mut visual));
        wait_until(
            visual.executor(),
            "the toast to hide for the meeting",
            || visual.read(|cx| !is_showing(ready, cx)),
        );
        wait(40, &mut visual);
        assert!(
            !restarted(&mut visual),
            "the original deadline passes during the meeting without a restart"
        );
        assert!(visual.read(|cx| !is_showing(ready, cx)));

        block_on(capture.stop().unwrap()).unwrap().unwrap();
        wait_until(visual.executor(), "the meeting to finish", || {
            visual.executor().advance_clock(Duration::from_millis(50));
            !live(&mut visual)
        });
        assert!(
            !restarted(&mut visual),
            "no restart while the recording finalizes"
        );
        wait_until(visual.executor(), "a fresh countdown", || {
            visual.executor().advance_clock(Duration::from_millis(50));
            visual.read(|cx| is_showing(ready, cx))
        });
        assert!(counting(&mut visual));
        wait(25, &mut visual);
        assert!(
            !restarted(&mut visual),
            "the countdown starts over from 30 seconds"
        );

        visual.deactivate_window();
        visual.run_until_parked();
        assert!(
            !counting(&mut visual),
            "no countdown while the window isn't in front"
        );
        wait(40, &mut visual);
        assert!(!restarted(&mut visual));
        assert!(visual.read(|cx| is_showing(ready, cx)));

        visual.update(|window, _| window.activate_window());
        wait_until(visual.executor(), "the countdown to return", || {
            visual.executor().advance_clock(Duration::from_millis(50));
            counting(&mut visual)
        });
        wait(25, &mut visual);
        assert!(
            !restarted(&mut visual),
            "a fresh countdown after the window returns"
        );
        let later = visual.debug_bounds("cancel-countdown").unwrap();
        visual.simulate_click(later.center(), Default::default());
        wait(60, &mut visual);
        assert!(!restarted(&mut visual), "Later cancels the countdown");
        assert!(visual.read(|cx| !is_showing(ready, cx)));
        block_on(app.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_recording_shortcut_stops_what_records_while_start_recording_only_adds_a_note(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{
            native_events::NativeEvent, platform::tray::TrayAction, test_support::wait_until,
        };

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel();
        let capture = install_capture(&app, Some(gate), cx);
        let window = cx.read(|cx| app.app_entity.read(cx).window);
        let send = |event: NativeEvent, cx: &mut gpui::TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                app.app_entity
                    .update(cx, |app, cx| app.native_event(event, window, cx))
            })
            .unwrap();
        };
        let reach = |phases: &[Phase], cx: &mut gpui::TestAppContext| {
            wait_until(cx.executor(), "the capture phase", || {
                cx.update(|cx| app.app_entity.update(cx, |app, cx| app.native_tick(cx)));
                let phase = capture.take_update(u64::MAX).phase;
                let starting =
                    cx.read(|cx| app.app_entity.read(cx).workspace().read(cx).is_creating());
                phases.contains(&phase) && starting == (phase == Phase::Loading)
            });
        };
        let notes = || {
            futures::executor::block_on(
                app.runtime
                    .submit(|services| async move {
                        sqlx::query_scalar::<_, i64>(
                            "SELECT COUNT(*) FROM sessions WHERE deleted_at IS NULL",
                        )
                        .fetch_one(services.db.pool())
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let before = notes();
        let stopped = [Phase::Idle, Phase::Failed];

        send(NativeEvent::ToggleRecording, cx);
        reach(&[Phase::Loading], cx);
        send(NativeEvent::ToggleRecording, cx);
        release.send(()).unwrap();
        reach(&stopped, cx);
        assert!(capture.active_capture().is_none());
        assert_eq!(notes(), before + 1);

        send(NativeEvent::ToggleRecording, cx);
        reach(&[Phase::Listening], cx);
        assert_eq!(notes(), before + 2);
        let recording = capture.take_update(u64::MAX).session;

        send(NativeEvent::Action(TrayAction::StartMeeting), cx);
        wait_until(cx.executor(), "a plain note", || notes() == before + 3);
        cx.run_until_parked();
        assert_eq!(settled(&capture), (Phase::Listening, recording.clone()));
        assert_ne!(
            cx.read(|cx| app
                .app_entity
                .read(cx)
                .workspace()
                .read(cx)
                .visible_session(cx)),
            recording
        );

        send(NativeEvent::ToggleRecording, cx);
        reach(&stopped, cx);
        assert!(capture.active_capture().is_none());
        assert_eq!(notes(), before + 3);
        futures::executor::block_on(app.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stop_confirmation_after_recording_changed_stops_nothing(cx: &mut gpui::TestAppContext) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let capture = install_capture(&app, None, cx);
        let earlier = app.session_id.clone();
        let later = futures::executor::block_on(
            app.runtime
                .create_note("Later meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;

        futures::executor::block_on(capture.start(earlier.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(earlier.clone())));

        futures::executor::block_on(capture.stop().unwrap())
            .unwrap()
            .unwrap();
        futures::executor::block_on(capture.start(later.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(later.clone())));
        cx.update(|cx| app.app_entity.update(cx, |app, cx| app.native_tick(cx)));
        cx.run_until_parked();
        let note = |event: crate::workspace::OpenNote, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                app.app_entity.update(cx, |app, cx| {
                    app.workspace()
                        .update(cx, |workspace, cx| workspace.handle_note(&event, cx))
                })
            });
            cx.run_until_parked();
        };
        note(
            crate::workspace::OpenNote::StopListening(earlier.clone()),
            cx,
        );
        futures::executor::block_on(capture.devices().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(later.clone())));

        cx.update(|cx| {
            app.app_entity.update(cx, |app, cx| {
                app.workspace().update(cx, |workspace, cx| {
                    workspace.set_recording(later.clone(), false, cx);
                    workspace.set_recording(earlier.clone(), true, cx);
                })
            })
        });
        note(
            crate::workspace::OpenNote::Delete([earlier, later].into()),
            cx,
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while capture.take_update(u64::MAX).phase == Phase::Listening {
            assert!(
                std::time::Instant::now() < deadline,
                "the deleted note kept recording"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(capture.active_capture().is_none());
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn a_stop_while_the_recording_starts_ends_it_once_started(cx: &mut gpui::TestAppContext) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel();
        let capture = install_capture(&app, Some(gate), cx);
        let starting = capture.start(app.session_id.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.take_update(u64::MAX).session.as_ref() != Some(&app.session_id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the start never began"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(capture.take_update(u64::MAX).phase, Phase::Loading);
        assert!(capture.active_capture().is_none());

        let slept = crate::meeting::automation::Request::Stop(app.session_id.clone());
        cx.update(|cx| {
            let window = cx
                .windows()
                .into_iter()
                .find(|window| window.downcast::<ApplicationView>().is_some())
                .unwrap();
            cx.update_window(window, |_, window, cx| {
                app.app_entity
                    .update(cx, |app, cx| app.automation_request(&slept, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        release.send(()).unwrap();
        futures::executor::block_on(starting).unwrap().unwrap();
        futures::executor::block_on(capture.devices().unwrap())
            .unwrap()
            .unwrap();

        assert_ne!(settled(&capture).0, Phase::Listening);
        assert!(capture.active_capture().is_none());
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn a_stop_for_a_note_that_fails_to_start_spares_the_next_recording(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel::<()>();
        let capture = install_capture(&app, Some(gate), cx);
        let later = futures::executor::block_on(
            app.runtime
                .create_note("Later meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let starting = capture.start(app.session_id.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.take_update(u64::MAX).session.as_ref() != Some(&app.session_id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the start never began"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let next = capture.start(later.clone()).unwrap();

        let slept = crate::meeting::automation::Request::Stop(app.session_id.clone());
        cx.update(|cx| {
            let window = cx
                .windows()
                .into_iter()
                .find(|window| window.downcast::<ApplicationView>().is_some())
                .unwrap();
            cx.update_window(window, |_, window, cx| {
                app.app_entity
                    .update(cx, |app, cx| app.automation_request(&slept, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        drop(release);
        assert!(futures::executor::block_on(starting).unwrap().is_err());
        futures::executor::block_on(next).unwrap().unwrap();
        futures::executor::block_on(capture.devices().unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(settled(&capture), (Phase::Listening, Some(later)));
        futures::executor::block_on(capture.stop().unwrap())
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !matches!(
            capture.take_update(u64::MAX).phase,
            Phase::Idle | Phase::Failed
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the recording never finished saving"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn a_sleep_stop_that_lands_after_the_recording_moved_spares_the_next_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel::<()>();
        let capture = install_capture(&app, Some(gate), cx);
        let later = futures::executor::block_on(
            app.runtime
                .create_note("Later meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let starting = capture.start(app.session_id.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.take_update(u64::MAX).session.as_ref() != Some(&app.session_id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the start never began"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let next = capture.start(later.clone()).unwrap();

        let slept = crate::meeting::automation::Request::Stop(app.session_id.clone());
        drop(release);
        assert!(futures::executor::block_on(starting).unwrap().is_err());
        futures::executor::block_on(next).unwrap().unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(later.clone())));
        cx.update(|cx| {
            let window = cx
                .windows()
                .into_iter()
                .find(|window| window.downcast::<ApplicationView>().is_some())
                .unwrap();
            cx.update_window(window, |_, window, cx| {
                app.app_entity
                    .update(cx, |app, cx| app.automation_request(&slept, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        futures::executor::block_on(capture.devices().unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(settled(&capture), (Phase::Listening, Some(later)));
        futures::executor::block_on(capture.stop().unwrap())
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !matches!(
            capture.take_update(u64::MAX).phase,
            Phase::Idle | Phase::Failed
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the recording never finished saving"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn a_stop_for_several_notes_ends_the_one_whose_queued_start_runs_first(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel::<()>();
        let capture = install_capture(&app, Some(gate), cx);
        let queued = futures::executor::block_on(
            app.runtime
                .create_note("Queued meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id;
        let starting = capture.start(app.session_id.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.take_update(u64::MAX).session.as_ref() != Some(&app.session_id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the start never began"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let next = capture.start(queued.clone()).unwrap();

        let stopped = capture
            .stop_sessions(vec![app.session_id.clone(), queued.clone()])
            .unwrap();
        drop(release);
        assert!(futures::executor::block_on(starting).unwrap().is_err());
        futures::executor::block_on(next).unwrap().unwrap();
        futures::executor::block_on(stopped).unwrap().unwrap();

        assert_ne!(settled(&capture).0, Phase::Listening);
        assert!(capture.active_capture().is_none());
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    fn locked_while_recording(app: &PauseTestApp, cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            lock::install_for_test(app.runtime.clone(), [app.session_id.clone()].into(), cx)
        });
        crate::meeting::access::open(&app.session_id.0);
    }

    fn open_to_meeting_work(session: &SessionId) -> bool {
        crate::meeting::access::param()
            .as_str()
            .unwrap()
            .contains(&*session.0)
    }

    #[gpui::test]
    fn locking_the_app_cancels_a_pending_start_but_not_a_running_or_later_one(
        cx: &mut gpui::TestAppContext,
    ) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Lock {
            SavingTitle,
            TitleNotSaved,
            StoringNote,
            Deleted,
            Loading,
            ThenOtherNote,
            ThenSameNote,
            Recording,
            BeforeStart,
        }

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for at in [
            Lock::SavingTitle,
            Lock::TitleNotSaved,
            Lock::StoringNote,
            Lock::Deleted,
            Lock::Loading,
            Lock::ThenOtherNote,
            Lock::ThenSameNote,
            Lock::Recording,
            Lock::BeforeStart,
        ] {
            let app = start_pause_test_app(cx);
            let (release_start, start_gate) = oneshot::channel::<()>();
            let capture = install_capture(&app, Some(start_gate), cx);
            let workspace = cx.read(|cx| app.app_entity.read(cx).workspace.clone());
            let approve = cx.update(|cx| {
                lock::install_for_test(app.runtime.clone(), Default::default(), cx);
                lock::lock_for_test(cx)
            });
            let set_locked = |locked: bool, cx: &mut gpui::TestAppContext| {
                cx.run_until_parked();
                approve.store(!locked, std::sync::atomic::Ordering::SeqCst);
                cx.update(|cx| match locked {
                    true => lock::main_hidden(cx),
                    false => {
                        lock::main_shown(cx);
                        lock::unlock_app(cx).detach();
                    }
                });
                cx.run_until_parked();
                assert_eq!(cx.read(lock::app_locked), locked, "{at:?}");
            };
            let reach = |phase: Phase, cx: &mut gpui::TestAppContext| {
                crate::test_support::wait_until(cx.executor(), "the capture phase", || {
                    cx.update(|cx| app.app_entity.update(cx, |app, cx| app.native_tick(cx)));
                    capture.take_update(u64::MAX).phase == phase
                        && cx.read(|cx| workspace.read(cx).is_creating())
                            == (phase == Phase::Loading)
                });
            };
            let record = |cx: &mut gpui::TestAppContext| {
                cx.update(|cx| app.app_entity.update(cx, |app, cx| app.new_recording(cx)));
                cx.run_until_parked();
            };
            let rename = |title: &str, cx: &mut gpui::TestAppContext| {
                cx.update(|cx| {
                    let note = workspace.read(cx).note().clone();
                    note.update(cx, |note, cx| note.edit_title_draft(title.into(), cx))
                });
            };

            set_locked(false, cx);
            let run_sql = |sql: &'static str| {
                futures::executor::block_on(
                    app.runtime
                        .submit(move |services| async move {
                            sqlx::query(sql)
                                .execute(services.db.pool())
                                .await
                                .map(|_| ())
                                .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            if at == Lock::TitleNotSaved {
                run_sql(
                    "CREATE TRIGGER refuse_rename BEFORE UPDATE OF title ON sessions
                     BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
                );
            }
            if matches!(at, Lock::SavingTitle | Lock::TitleNotSaved) {
                cx.update(|cx| {
                    app.app_entity.update(cx, |view, cx| {
                        view.leave_product(Route::Session(app.session_id.clone()), cx)
                    })
                });
                crate::test_support::wait_until(cx.executor(), "the open note", || {
                    cx.read(|cx| workspace.read(cx).visible_session(cx).is_some())
                });
                rename("Last meeting", cx);
            }
            let (release_store, store_gate) = oneshot::channel::<()>();
            let _held = app
                .runtime
                .submit(move |_| async move {
                    let _ = store_gate.await;
                    Ok(())
                })
                .unwrap();
            if at == Lock::BeforeStart {
                set_locked(true, cx);
            }
            record(cx);
            if at == Lock::StoringNote {
                rename("Typed early", cx);
            }
            if at == Lock::Deleted {
                cx.update(|cx| {
                    workspace.update(cx, |workspace, cx| {
                        let Route::Session(id) = workspace.current_route() else {
                            panic!("no new note opened");
                        };
                        workspace.handle_note(&crate::workspace::OpenNote::Delete([id].into()), cx)
                    })
                });
            }
            if matches!(
                at,
                Lock::SavingTitle | Lock::TitleNotSaved | Lock::StoringNote | Lock::Deleted
            ) {
                set_locked(true, cx);
                set_locked(false, cx);
                set_locked(true, cx);
            }
            release_store.send(()).unwrap();
            if matches!(at, Lock::Loading | Lock::ThenOtherNote | Lock::ThenSameNote) {
                reach(Phase::Loading, cx);
                let mut next = app.session_id.clone();
                if at == Lock::ThenSameNote {
                    next = capture.take_update(u64::MAX).session.unwrap();
                    set_locked(true, cx);
                    set_locked(false, cx);
                }
                if at != Lock::Loading {
                    workspace.update(cx, |_, cx| {
                        cx.emit(WorkspaceEvent::Meeting(MeetingIntent::Start {
                            session_id: next,
                        }))
                    });
                }
                set_locked(true, cx);
            }
            release_start.send(()).unwrap();
            if at == Lock::Recording {
                reach(Phase::Listening, cx);
                set_locked(true, cx);
            }

            let records = matches!(at, Lock::Recording | Lock::BeforeStart);
            let ends = if records {
                Phase::Listening
            } else {
                Phase::Idle
            };
            reach(ends, cx);
            set_locked(false, cx);
            futures::executor::block_on(capture.devices().unwrap())
                .unwrap()
                .unwrap();
            reach(ends, cx);
            assert_eq!(capture.active_capture().is_some(), records, "{at:?}");
            assert_eq!(
                cx.read(|cx| toasts::message(RECORDING_MISSED, cx)),
                (!records && at != Lock::Deleted).then(|| LOCKED_BEFORE_RECORDING.to_string()),
                "{at:?}"
            );
            if !records && at != Lock::Deleted {
                crate::test_support::wait_until(cx.executor(), "the kept note", || {
                    cx.read(|cx| workspace.read(cx).visible_session(cx).is_some())
                });
                let kept = cx
                    .read(|cx| workspace.read(cx).visible_session(cx))
                    .unwrap();
                assert_eq!(kept == app.session_id, at == Lock::TitleNotSaved, "{at:?}");
                if at == Lock::TitleNotSaved {
                    run_sql("DROP TRIGGER refuse_rename");
                }
                let leftovers = futures::executor::block_on(
                    app.runtime
                        .submit(|services| async move {
                            sqlx::query_scalar::<_, i64>(
                                "SELECT (SELECT COUNT(*) FROM transcripts) + (SELECT COUNT(*) FROM app_settings WHERE id LIKE 'capture_lifecycle_pending:%')",
                            )
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap();
                assert_eq!(leftovers, 0, "{at:?}");
                record(cx);
                reach(Phase::Listening, cx);
                assert!(!cx.read(|cx| toasts::is_showing(RECORDING_MISSED, cx)));
                assert_ne!(
                    capture.take_update(u64::MAX).session,
                    Some(kept.clone()),
                    "{at:?}"
                );
                let title = futures::executor::block_on(
                    app.runtime
                        .submit(move |services| async move {
                            sqlx::query_scalar::<_, String>(
                                "SELECT title FROM sessions WHERE id = ? AND deleted_at IS NULL",
                            )
                            .bind(kept.0.to_string())
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(|error| ServiceError::Failed(error.to_string().into()))
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap();
                let expected = match at {
                    Lock::StoringNote => "Typed early",
                    Lock::TitleNotSaved => "Last meeting",
                    _ => "Untitled note",
                };
                assert_eq!(title, expected, "{at:?}");
            }
            futures::executor::block_on(capture.stop().unwrap())
                .unwrap()
                .unwrap();
            crate::test_support::block_until("the recording to save", || {
                matches!(
                    capture.take_update(u64::MAX).phase,
                    Phase::Idle | Phase::Failed
                ) && capture.saving_in_background().is_empty()
            });
            let _ = futures::executor::block_on(app.runtime.shutdown());
            let window = cx.read(|cx| app.app_entity.read(cx).window);
            cx.update_window(window, |_, window, _| window.remove_window())
                .unwrap();
        }
    }

    fn later_note(app: &PauseTestApp) -> SessionId {
        futures::executor::block_on(
            app.runtime
                .create_note("Later meeting".into())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .summary
        .id
    }

    fn install_saving_capture(app: &PauseTestApp, cx: &mut gpui::TestAppContext) -> CaptureService {
        let resolver: crate::meeting::capture::StartResolver = Arc::new(|session| {
            Box::pin(async move {
                Ok(crate::meeting::capture::CaptureConfig {
                    params: anlg_listener_core::actors::SessionParams {
                        session_id: session.0.to_string(),
                        retain_audio: Some(true),
                        languages: Vec::new(),
                        onboarding: false,
                        transcription_mode: anlg_listener_core::TranscriptionMode::Batch,
                        model: "fixture-batch".into(),
                        base_url: "http://127.0.0.1:1".into(),
                        api_key: String::new(),
                        keywords: Vec::new(),
                        mic_device: None,
                        participant_human_ids: Vec::new(),
                        self_human_id: None,
                        speaker_assignments: Vec::new(),
                        capture_started_at_ms: None,
                        preserve_existing_archive: false,
                    },
                    provider: "fixture".into(),
                    retention: crate::meeting::model::Retention::Forever,
                    memo: String::new(),
                    recovery: Some(Arc::new(|_, _| {
                        Box::pin(async { Err(ServiceError::Failed("nothing to repair".into())) })
                    })),
                    setup: None,
                    substituted: None,
                })
            })
        });
        let capture = CaptureService::spawn(
            app.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(ProfileStorage {
                root: app._profile.path().to_path_buf(),
                vault: app.vault.clone(),
            }),
            resolver,
        )
        .unwrap();
        cx.update(|cx| {
            app.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<MeetingServices>().capture = capture.clone();
        });
        capture
    }

    fn stop_and_settle(capture: &CaptureService) {
        futures::executor::block_on(capture.stop().unwrap())
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !matches!(
            capture.take_update(u64::MAX).phase,
            Phase::Idle | Phase::Failed
        ) {
            assert!(
                std::time::Instant::now() < deadline,
                "the recording never finished saving"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui::test]
    fn a_recording_that_saves_right_before_the_next_start_still_completes(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let capture = install_saving_capture(&app, cx);
        let later = later_note(&app);
        let transcribed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _transcribed = cx.update(|cx| {
            let transcribed = transcribed.clone();
            let uploads = crate::meeting::upload::Uploads::global(cx);
            cx.subscribe(&uploads, move |_, event, _| {
                if let crate::meeting::upload::UploadEvent::Transcribed(session) = event {
                    transcribed.lock().unwrap().push(session.clone());
                }
            })
        });

        futures::executor::block_on(capture.start(app.session_id.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            settled(&capture),
            (Phase::Listening, Some(app.session_id.clone()))
        );
        locked_while_recording(&app, cx);
        stop_and_settle(&capture);
        assert_eq!(capture.take_update(u64::MAX).phase, Phase::Idle);
        futures::executor::block_on(capture.start(later.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(later.clone())));
        cx.update(|cx| app.app_entity.update(cx, |app, cx| app.native_tick(cx)));
        cx.run_until_parked();

        assert_eq!(
            transcribed.lock().unwrap().as_slice(),
            std::slice::from_ref(&app.session_id)
        );
        assert!(
            !open_to_meeting_work(&app.session_id),
            "a locked note whose recording saved must close to meeting work"
        );
        stop_and_settle(&capture);
        crate::meeting::access::close(&app.session_id.0);
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn quitting_after_a_deletion_keeps_waiting_words_unless_the_note_stays_deleted(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::wait_until;
        use futures::executor::block_on;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Deletion {
            Kept,
            UndoneRightBeforeQuitting,
            Refused,
            CalendarWriteFails,
        }

        let _capture_lock = block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        for deletion in [
            Deletion::Kept,
            Deletion::UndoneRightBeforeQuitting,
            Deletion::Refused,
            Deletion::CalendarWriteFails,
        ] {
            let app = start_pause_test_app(cx);
            let capture = install_saving_capture(&app, cx);
            let sql = |sql: &'static str| {
                block_on(
                    app.runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), Vec::new())
                                .await
                                .map_err(crate::meeting::model::failure)
                        })
                        .unwrap()
                        .receive(),
                )
                .unwrap()
            };
            sql(
                "INSERT INTO transcripts (id, session_id, started_at_ms) SELECT 'recorded', id, 1000 FROM sessions",
            );
            if deletion == Deletion::Refused {
                sql(
                    "CREATE TRIGGER refuse BEFORE UPDATE OF deleted_at ON sessions BEGIN SELECT RAISE(ABORT, 'refused'); END",
                );
            }
            if deletion == Deletion::CalendarWriteFails {
                sql("UPDATE sessions SET event_json = '{\"tracking_id\":\"event\"}'");
                sql(
                    "CREATE TRIGGER refuse BEFORE INSERT ON app_settings WHEN NEW.id = 'ignored_events' BEGIN SELECT RAISE(ABORT, 'refused'); END",
                );
            }
            let hold_runtime = || {
                (0..4)
                    .map(|_| {
                        let (release, held) = oneshot::channel::<()>();
                        drop(
                            app.runtime
                                .submit(move |_| async move {
                                    let _ = held.await;
                                    Ok(())
                                })
                                .unwrap(),
                        );
                        release
                    })
                    .collect::<Vec<_>>()
            };
            wait_until(cx.executor(), "the transcript writers", || {
                capture.persistence_group().is_some()
            });
            let lease = block_on(
                capture
                    .persistence_group()
                    .unwrap()
                    .transcript(&app.runtime, "recorded".into()),
            )
            .unwrap();
            let workspace = cx.read(|cx| app.app_entity.read(cx).workspace.clone());
            workspace.update(cx, |workspace, cx| {
                workspace.handle_note(
                    &crate::workspace::OpenNote::Delete(Arc::from([app.session_id.clone()])),
                    cx,
                )
            });
            wait_until(cx.executor(), "the open notes to save", || {
                cx.read(|cx| {
                    let app = app.app_entity.read(cx);
                    !app.pins_saving && app.pins_pending.is_none()
                })
            });
            let deleted = matches!(
                deletion,
                Deletion::Kept | Deletion::UndoneRightBeforeQuitting
            );
            if deleted {
                wait_until(cx.executor(), "the deletion", || {
                    !sql("SELECT 1 FROM sessions WHERE deleted_at IS NOT NULL").is_empty()
                });
            }
            block_on(lease.push(anlg_listener_core::LiveTranscriptDelta {
                new_words: vec![anlg_transcript::FinalizedWord {
                    id: "word".into(),
                    text: "waiting".into(),
                    start_ms: 0,
                    end_ms: 100,
                    channel: 0,
                    state: anlg_transcript::WordState::Final,
                    speaker_index: None,
                }],
                replaced_ids: Vec::new(),
                partials: Vec::new(),
            }))
            .unwrap();
            let mut error = lease.error.clone();
            if deleted {
                block_on(error.wait_for(Option::is_some)).unwrap();
            }
            drop(lease);
            let mut busy = Vec::new();
            if deletion == Deletion::UndoneRightBeforeQuitting {
                busy = hold_runtime();
                let window = cx.read(|cx| app.app_entity.read(cx).window);
                assert!(
                    cx.update_window(window, |_, window, cx| toasts::trigger_action(
                        &format!("undo-delete:{}", app.session_id.0),
                        window,
                        cx
                    ))
                    .unwrap()
                );
            }

            cx.update(|cx| app.app_entity.update(cx, |app, cx| app.request_quit(cx)));
            assert!(
                cx.read(|cx| app.app_entity.read(cx).closing),
                "{deletion:?}"
            );
            drop(busy);
            wait_until(cx.executor(), "quit to finish", || {
                cx.executor().advance_clock(Duration::from_millis(5));
                cx.read(|cx| app.app_entity.read(cx).drained)
            });
            assert!(
                matches!(
                    *app.runtime.state().borrow(),
                    desktop_runtime::RuntimeState::Closed(Ok(()))
                ),
                "{deletion:?}"
            );

            let (runtime, ready) = RuntimeHandle::start(Profile {
                database: app._profile.path().join("library.sqlite"),
            })
            .unwrap();
            block_on(ready.receive()).unwrap();
            let kept = block_on(
                runtime
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT 1 FROM transcripts t JOIN sessions s ON s.id = t.session_id WHERE s.deleted_at IS NULL AND t.words_json LIKE '%waiting%'".into(),
                                Vec::new(),
                            )
                            .await
                            .map_err(crate::meeting::model::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            assert_eq!(kept.is_empty(), deletion == Deletion::Kept, "{deletion:?}");
            block_on(runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn a_failed_start_followed_by_a_start_in_the_same_tick_reports_the_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let (release, gate) = oneshot::channel::<()>();
        let capture = install_capture(&app, Some(gate), cx);
        let later = later_note(&app);
        let starting = capture.start(app.session_id.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while capture.take_update(u64::MAX).session.as_ref() != Some(&app.session_id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the start never began"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        locked_while_recording(&app, cx);
        let next = capture.start(later.clone()).unwrap();
        drop(release);
        assert!(futures::executor::block_on(starting).unwrap().is_err());
        futures::executor::block_on(next).unwrap().unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(later)));
        cx.update(|cx| app.app_entity.update(cx, |app, cx| app.native_tick(cx)));
        cx.run_until_parked();

        assert!(
            !open_to_meeting_work(&app.session_id),
            "a locked note whose recording failed to start must close to meeting work"
        );
        stop_and_settle(&capture);
        crate::meeting::access::close(&app.session_id.0);
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn a_recording_moved_to_on_device_transcription_says_why_once(cx: &mut gpui::TestAppContext) {
        use crate::meeting::config::{OnDeviceStatus, ProviderServices, Setup};

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let session = app.session_id.clone();
        let providers = ProviderServices {
            runtime: app.runtime.clone(),
            api_url: "http://127.0.0.1:9".into(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Ok("http://127.0.0.1:9".into()) })),
            on_device: Arc::new(|| {
                Box::pin(async {
                    OnDeviceStatus {
                        installed_stt_models: ["whisper-small".to_owned()].into(),
                        ..Default::default()
                    }
                })
            }),
            secret: Arc::new(|_, _| Box::pin(async { Ok(None) })),
            secret_write: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let capture = CaptureService::spawn(
            app.runtime.clone(),
            Arc::new(anlg_audio_mock::MockAudio::new(1)),
            Arc::new(ProfileStorage {
                root: app._profile.path().to_path_buf(),
                vault: app.vault.clone(),
            }),
            providers.start_resolver(),
        )
        .unwrap();
        cx.update(|cx| {
            app.app_entity.update(cx, |app, _| {
                app.services.as_mut().unwrap().capture = capture.clone();
            });
            cx.global_mut::<MeetingServices>().capture = capture.clone();
        });
        let live = cx.read(crate::meeting::live::LiveState::global).unwrap();
        let reports = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _reports = cx.update(|cx| {
            let reports = reports.clone();
            cx.subscribe(&live, move |_, event: &CaptureEvent, _| {
                if matches!(event, CaptureEvent::Changed(..)) {
                    reports.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
        });
        let notice = cx.read(|cx| crate::meeting::live::on_device_notice(Setup::Provider, cx));
        let shown = |cx: &mut gpui::TestAppContext| {
            cx.read(|cx| {
                let substituted = live.read(cx).session(&session).and_then(|l| l.substituted);
                (toasts::is_showing(&notice, cx), substituted)
            })
        };
        let wait = |cx: &mut gpui::TestAppContext,
                    done: &dyn Fn(&mut gpui::TestAppContext) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !done(cx) {
                assert!(std::time::Instant::now() < deadline, "timed out");
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        futures::executor::block_on(capture.start(session.clone()).unwrap())
            .unwrap()
            .unwrap();
        wait(cx, &|cx| shown(cx) == (true, Some(Setup::Provider)));

        cx.update(|cx| toasts::dismiss(&notice, cx));
        let seen = reports.load(std::sync::atomic::Ordering::SeqCst);
        wait(cx, &|_| {
            reports.load(std::sync::atomic::Ordering::SeqCst) >= seen + 3
        });
        assert_eq!(shown(cx), (false, Some(Setup::Provider)));

        stop_and_settle(&capture);
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }

    #[gpui::test]
    fn scheduled_audio_cleanup_keeps_a_deleted_recording_until_undo_ends(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::wait_until;
        use crate::workspace::{NoteEvent, OpenNote};

        let _capture_lock =
            futures::executor::block_on(crate::meeting::capture::CAPTURE_TEST_LOCK.lock());
        let app = start_pause_test_app(cx);
        let capture = install_saving_capture(&app, cx);
        let session = app.session_id.clone();
        let sessions = app.vault.join("sessions");
        futures::executor::block_on(capture.start(session.clone()).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settled(&capture), (Phase::Listening, Some(session.clone())));
        stop_and_settle(&capture);
        let recording = sessions.join(session.0.as_ref()).join("audio.mp3");
        let recorded = std::fs::read(&recording).unwrap();

        let flag = |sql: &'static str, id: String| {
            futures::executor::block_on(
                app.runtime
                    .submit(move |services| async move {
                        sqlx::query_scalar::<_, bool>(sql)
                            .bind(id)
                            .fetch_one(services.db.pool())
                            .await
                            .map_err(crate::meeting::model::failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let deleted = || {
            flag(
                "SELECT deleted_at IS NOT NULL FROM sessions WHERE id = ?",
                session.0.to_string(),
            )
        };
        let sweep = |id: &'static str, cx: &mut gpui::TestAppContext| {
            let audio = sessions.join(id).join("audio.mp3");
            std::fs::create_dir_all(audio.parent().unwrap()).unwrap();
            std::fs::write(&audio, b"committed deletion").unwrap();
            futures::executor::block_on(
                app.runtime
                    .submit(move |services| async move {
                        for sql in [
                            "INSERT INTO sessions (id, deleted_at) VALUES (?1, '2026-12-01T00:00:00.000Z')",
                            "INSERT INTO session_attachments (id, session_id, source_type, source_id, deleted_at) VALUES ('session-audio:' || ?1, ?1, 'session_audio', 'primary', '2026-12-01T00:00:00.000Z')",
                        ] {
                            sqlx::query(sql)
                                .bind(id)
                                .execute(services.db.pool())
                                .await
                                .map_err(crate::meeting::model::failure)?;
                        }
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            wait_until(cx.executor(), "a scheduled audio sweep", || {
                cx.executor().advance_clock(Duration::from_secs(1));
                !audio.exists()
            });
        };
        let delete = |cx: &mut gpui::TestAppContext| {
            let note = cx.read(|cx| app.app_entity.read(cx).workspace.read(cx).note().clone());
            note.update(cx, |_, cx| {
                cx.emit(NoteEvent::Request(OpenNote::Delete(
                    vec![session.clone()].into(),
                )))
            });
            wait_until(cx.executor(), "the deleted note", deleted);
        };
        let hold_undo = |held: bool, cx: &mut gpui::TestAppContext| {
            let toasts = cx.read(|cx| app.app_entity.read(cx).toasts.clone());
            toasts.update(cx, |toasts, cx| toasts.set_hidden(held, cx));
        };

        delete(cx);
        hold_undo(true, cx);
        sweep("zz-during-undo", cx);
        hold_undo(false, cx);
        let window = cx.read(|cx| app.app_entity.read(cx).window);
        let undone = cx.update(|cx| {
            cx.update_window(window, |_, window, cx| {
                toasts::trigger_action(&format!("undo-delete:{}", session.0), window, cx)
            })
            .unwrap()
        });
        assert!(undone);
        wait_until(cx.executor(), "the restored note", || !deleted());
        assert!(
            std::fs::read(&recording).is_ok_and(|audio| audio == recorded),
            "Undo must restore the note with its recording"
        );

        delete(cx);
        wait_until(cx.executor(), "the end of the Undo window", || {
            cx.executor().advance_clock(Duration::from_secs(1));
            !recording.exists()
        });
        sweep("zz-after-undo", cx);
        assert!(flag(
            "SELECT availability = 'absent' FROM attachment_local_state WHERE session_id = ?",
            session.0.to_string(),
        ));
        let _ = futures::executor::block_on(app.runtime.shutdown());
    }
}
