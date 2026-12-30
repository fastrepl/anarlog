use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anlg_camera_watermark_core::{
    CameraAccess, CameraAvailability, CameraBackground, CameraScene, CameraWatermarkState,
    ExtensionSetup,
};
use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use futures::future::{Either, select};
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, KeyUpEvent,
    Render, SharedString, Subscription, Window, div, prelude::*, px,
};
use serde_json::Value;

use crate::ui::{
    input::{InputEvent, TextInput},
    theme::{Theme, theme},
};

use super::{
    controls,
    settings::{self, Setting, Snapshot},
    trial::{KEY_REPEAT_DELAY, KEY_REPEAT_GAP},
};
use crate::ui::a11y::Accessible;

pub(crate) const GENERAL_SETTINGS_KEYS: &[&str] = &[
    "autostart",
    "automatic_updates",
    "restart_for_updates",
    "auto_join_scheduled_meetings",
    "auto_start_scheduled_meetings",
    "auto_pre_meeting_brief",
    "auto_stop_meetings",
    "floating_bar_enabled",
    "show_app_in_dock",
    "show_tray_icon",
    "notification_detect",
    "consent_auto_send_chat",
    "capture_meeting_chat",
    "capture_shared_screens",
];

const WATCH_RETRY: Duration = Duration::from_secs(2);

type OnSelect = Rc<dyn Fn(&mut PreferencesView, String, &mut Context<PreferencesView>)>;

pub struct SelectOption {
    pub value: SharedString,
    pub label: SharedString,
    pub detail: Option<SharedString>,
    pub locale: &'static str,
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            detail: None,
            locale: crate::i18n::SOURCE_LOCALE,
        }
    }

    pub fn localized(value: impl Into<SharedString>, label: crate::i18n::LocalizedText) -> Self {
        Self {
            value: value.into(),
            label: label.text.into(),
            detail: None,
            locale: label.locale,
        }
    }

    pub(super) fn matches(&self, query: &str) -> bool {
        format!(
            "{} {}",
            self.label,
            self.detail.as_deref().unwrap_or_default()
        )
        .to_lowercase()
        .contains(query.trim().to_lowercase().as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShortcutCapture {
    Dictation,
    Recording,
}

pub struct PreferencesView {
    pub(super) runtime: RuntimeHandle,
    pub(super) storage_locations: Option<super::services::StorageLocations>,
    pub section: &'static str,
    snapshot: Option<Arc<Snapshot>>,
    desired: BTreeMap<String, Value>,
    saving: BTreeSet<String>,
    confirmed: BTreeMap<String, Setting>,
    pub(super) menu: Option<&'static str>,
    pub(super) menu_search: Entity<TextInput>,
    pub(super) language_highlight: Option<SharedString>,
    pub(super) language_scroll: gpui::ScrollHandle,
    pub(super) menu_opener: Option<FocusHandle>,
    menu_closed_by: Option<(String, Instant, Duration)>,
    pub(super) dictionary_input: Entity<TextInput>,
    pub(super) spoken_input: Entity<TextInput>,
    pub(super) spoken_index: Option<usize>,
    pub(super) page_scroll: gpui::ScrollHandle,
    cancellation: CancellationToken,
    status: Option<String>,
    active: bool,
    pub(super) lock_available: bool,
    pub(super) dictation_access_missing: Vec<crate::platform::permissions::Permission>,
    pub(super) authenticating: bool,
    pub(super) microphones: Vec<String>,
    pub(super) shortcut_capture: Option<ShortcutCapture>,
    pub(super) dictation_shortcut_focus: gpui::FocusHandle,
    pub(super) recording_shortcut_focus: gpui::FocusHandle,
    pub(super) recorder_focus: [gpui::FocusHandle; 2],
    pub(super) shortcut_query: String,
    pub(super) dictation_try: Entity<TextInput>,
    pub(super) dictation_copied: Option<SharedString>,
    pub(super) ticket: super::ticket::Ticket,
    camera_state: Option<CameraWatermarkState>,
    camera_load: u64,
    camera_adding: bool,
    advanced: BTreeSet<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ServiceError> for PreferencesView {}
impl EventEmitter<super::PlanRequired> for PreferencesView {}
impl EventEmitter<super::OpenSettingsPage> for PreferencesView {}
impl EventEmitter<super::RestartToUpdate> for PreferencesView {}

impl PreferencesView {
    pub fn new(
        runtime: RuntimeHandle,
        storage_locations: Option<super::services::StorageLocations>,
        cx: &mut Context<Self>,
    ) -> Self {
        let menu_search = cx.new(|cx| TextInput::new(crate::i18n::t("Search...", cx), cx).inline());
        let subscription = cx.subscribe(&menu_search, |this: &mut Self, _, event, cx| {
            if matches!(event, InputEvent::Changed) {
                this.language_highlight = None;
            }
            cx.notify();
        });
        let dictionary_input = cx.new(|cx| {
            TextInput::new(
                crate::i18n::t("Add names, jargon, or product terms to prefer", cx),
                cx,
            )
            .inline()
        });
        let dictionary_subscription =
            cx.subscribe(&dictionary_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Submitted) && super::account::is_pro(cx) {
                    this.add_dictionary_terms(cx);
                }
            });
        let spoken_input = cx.new(|cx| TextInput::new("", cx).inline());
        let spoken_subscription = cx.subscribe(&spoken_input, |this, _, event, cx| match event {
            InputEvent::Submitted => this.add_spoken_language(cx),
            _ => {
                this.spoken_index = None;
                cx.notify();
            }
        });
        let dictation_try = cx.new(|cx| {
            TextInput::new(
                crate::i18n::t("Click here, then use your dictation shortcut.", cx),
                cx,
            )
            .inline()
            .multiline()
            .rows(2, None)
        });
        let (ticket, ticket_subscription) = super::ticket::Ticket::new(cx);
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let search_placeholder = crate::i18n::t("Search...", cx);
            this.menu_search
                .update(cx, |input, _| input.set_placeholder(search_placeholder));
            let dictionary_placeholder =
                crate::i18n::t("Add names, jargon, or product terms to prefer", cx);
            this.dictionary_input
                .update(cx, |input, _| input.set_placeholder(dictionary_placeholder));
            let dictation_placeholder =
                crate::i18n::t("Click here, then use your dictation shortcut.", cx);
            this.dictation_try
                .update(cx, |input, _| input.set_placeholder(dictation_placeholder));
            this.ticket.refresh_locale(cx);
            cx.notify();
        });
        let mut subscriptions = vec![
            subscription,
            dictionary_subscription,
            spoken_subscription,
            ticket_subscription,
            locale_subscription,
            cx.observe_global::<crate::contracts::ReadyUpdate>(|_, cx| cx.notify()),
        ];
        if let Some(status) = crate::dictation::DictationStatus::global(cx) {
            subscriptions.push(cx.observe(&status, |_, _, cx| cx.notify()));
        }
        if let Some(status) = crate::recording_shortcut::RecordingShortcutStatus::global(cx) {
            subscriptions.push(cx.observe(&status, |_, _, cx| cx.notify()));
        }
        cx.on_release(|this: &mut Self, cx| {
            if this.shortcut_capture.is_some() {
                this.set_shortcut_capture(None, cx);
            }
        })
        .detach();
        let mut this = Self {
            runtime,
            storage_locations,
            section: "app",
            advanced: BTreeSet::new(),
            snapshot: None,
            desired: BTreeMap::new(),
            saving: BTreeSet::new(),
            confirmed: BTreeMap::new(),
            menu: None,
            menu_search,
            language_highlight: None,
            language_scroll: gpui::ScrollHandle::new(),
            menu_opener: None,
            menu_closed_by: None,
            dictionary_input,
            spoken_input,
            spoken_index: None,
            page_scroll: gpui::ScrollHandle::new(),
            cancellation: CancellationToken::new(),
            status: None,
            active: true,
            lock_available: false,
            dictation_access_missing: Vec::new(),
            authenticating: false,
            microphones: Vec::new(),
            shortcut_capture: None,
            dictation_shortcut_focus: cx.focus_handle(),
            recording_shortcut_focus: cx.focus_handle(),
            recorder_focus: [cx.focus_handle(), cx.focus_handle()],
            shortcut_query: String::new(),
            dictation_try,
            dictation_copied: None,
            ticket,
            camera_state: None,
            camera_load: 0,
            camera_adding: false,
            _subscriptions: subscriptions,
        };
        this.watch(cx);
        this
    }

    fn watch(&mut self, cx: &mut Context<Self>) {
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        let cancel = self.cancellation.clone();
        let runtime = self.runtime.clone();
        let reply = settings::watch(&runtime);
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let error = match result {
                Ok(mut watch) => {
                    let error = loop {
                        if cancel.is_cancelled() {
                            break None;
                        }
                        let error = watch
                            .terminal_error()
                            .or_else(|| watch.errors.try_recv().ok());
                        if error.is_some() {
                            break error;
                        }
                        let rows = watch.snapshots.borrow_and_update().rows.clone();
                        if this.update(cx, |this, _| this.confirmed.clear()).is_err() {
                            break None;
                        }
                        let decoded = cx
                            .background_executor()
                            .spawn(async move { settings::decode(&rows) })
                            .await;
                        if cancel.is_cancelled()
                            || this.update(cx, |this, cx| this.show(decoded, cx)).is_err()
                        {
                            break None;
                        }
                        match select(
                            Box::pin(cancel.cancelled()),
                            Box::pin(watch.snapshots.changed()),
                        )
                        .await
                        {
                            Either::Left(_) | Either::Right((Err(_), _)) => break None,
                            Either::Right((Ok(()), _)) => {}
                        }
                    };
                    let _ = watch.unsubscribe().await;
                    error
                }
                Err(error) => Some(error),
            };
            let Some(error) = error else {
                return;
            };
            tracing::debug!(%error, "settings are read without live updates");
            if cancel.is_cancelled() || this.update(cx, |this, _| this.confirmed.clear()).is_err() {
                return;
            }
            let rows = async { settings::read(&runtime)?.receive().await }.await;
            let closed = matches!(rows, Err(ServiceError::Closed));
            let decoded = cx
                .background_executor()
                .spawn(async move { rows.and_then(|rows| settings::decode(&rows)) })
                .await;
            if cancel.is_cancelled()
                || this.update(cx, |this, cx| this.show(decoded, cx)).is_err()
                || closed
            {
                return;
            }
            cx.background_executor().timer(WATCH_RETRY).await;
            if !cancel.is_cancelled() {
                let _ = this.update(cx, |this, cx| this.watch(cx));
            }
        })
        .detach();
    }

    fn show(&mut self, decoded: desktop_runtime::Result<Snapshot>, cx: &mut Context<Self>) {
        match decoded {
            Ok(mut snapshot) => {
                snapshot.append(&mut self.confirmed);
                self.status = None;
                self.snapshot = Some(Arc::new(snapshot));
            }
            Err(error) => {
                let status = Some(error.to_string());
                if self.status != status {
                    self.status = status;
                    cx.emit(error);
                }
            }
        }
        cx.notify();
    }

    pub fn loaded(&self) -> bool {
        self.snapshot.is_some()
    }

    pub fn value(&self, key: &str) -> Value {
        self.desired
            .get(key)
            .cloned()
            .or_else(|| {
                self.snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.get(key))
                    .map(|setting| setting.value.clone())
            })
            .or_else(|| {
                settings::definition(key)
                    .ok()
                    .map(|def| def.default.clone())
            })
            .unwrap_or(Value::Null)
    }

    pub fn flag(&self, key: &str) -> bool {
        self.value(key) == Value::Bool(true)
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().to_owned()
    }

    pub fn writable(&self, key: &str) -> bool {
        settings::write_gate(key).is_none()
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .get(key)
                    .is_none_or(|setting| setting.source != "Managed")
            })
    }

    pub fn managed(&self, key: &str) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get(key))
            .is_some_and(|setting| setting.source == "Managed")
    }

    pub(super) fn lock_note(
        &self,
        key: &str,
        cx: &gpui::App,
    ) -> Option<crate::i18n::LocalizedText> {
        self.managed(key)
            .then(|| crate::i18n::t_resolved("Set by your IT administrator", cx))
    }

    pub(super) fn lock_banner(
        &self,
        keys: &[&str],
        colors: &Theme,
        cx: &gpui::App,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        keys.iter().any(|key| self.managed(key)).then(|| {
            let text = crate::i18n::t_resolved(
                "Some settings on this page are set by your IT administrator.",
                cx,
            );
            controls::lock_banner(text.text, colors).a11y_language(text.locale)
        })
    }

    pub fn set(&mut self, key: &str, value: Value, cx: &mut Context<Self>) {
        if let Some(reason) = settings::write_gate(key) {
            cx.emit(ServiceError::Unsupported(reason.into()));
            return;
        }
        self.desired.insert(key.to_owned(), value);
        self.flush(key.to_owned(), cx);
        cx.notify();
    }

    fn flush(&mut self, key: String, cx: &mut Context<Self>) {
        if self.saving.contains(&key) {
            return;
        }
        let (Some(value), Some(base)) = (
            self.desired.get(&key).cloned(),
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.get(&key))
                .cloned(),
        ) else {
            return;
        };
        if base.value == value {
            self.desired.remove(&key);
            return;
        }
        let previous_value = base.value.clone();
        let reply = settings::save(&self.runtime, key.clone(), base, value.clone());
        self.saving.insert(key.clone());
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.saving.remove(&key);
                match result {
                    Ok(setting) => {
                        let latest = this.desired.get(&key) == Some(&value);
                        if (latest || key != "capture_shared_screens")
                            && let Err(error) =
                                crate::platform::system_settings::apply(&key, &setting.value, cx)
                        {
                            cx.emit(error);
                        }
                        if key == "personalization_dictionary_terms" {
                            let before = super::pages::stored_terms(
                                previous_value.as_str().unwrap_or_default(),
                            );
                            let after = super::pages::stored_terms(
                                setting.value.as_str().unwrap_or_default(),
                            );
                            if after.len() > before.len() {
                                crate::telemetry::track(
                                    "dictionary_updated",
                                    &[
                                        ("operation", serde_json::json!("added")),
                                        ("term_count", serde_json::json!(after.len())),
                                        (
                                            "added_count",
                                            serde_json::json!(after.len() - before.len()),
                                        ),
                                    ],
                                );
                            } else if after.len() < before.len() {
                                crate::telemetry::track(
                                    "dictionary_updated",
                                    &[
                                        ("operation", serde_json::json!("removed")),
                                        ("term_count", serde_json::json!(after.len())),
                                        (
                                            "removed_count",
                                            serde_json::json!(before.len() - after.len()),
                                        ),
                                    ],
                                );
                            } else if after != before {
                                crate::telemetry::track(
                                    "dictionary_updated",
                                    &[
                                        ("operation", serde_json::json!("edited")),
                                        ("term_count", serde_json::json!(after.len())),
                                        ("edited_count", serde_json::json!(1)),
                                    ],
                                );
                            }
                        }
                        this.confirmed.insert(key.clone(), setting.clone());
                        if let Some(snapshot) = &mut this.snapshot {
                            Arc::make_mut(snapshot).insert(key.clone(), setting);
                        }
                        if let Some(snapshot) = &this.snapshot {
                            crate::telemetry::sync_settings_properties(snapshot);
                            if GENERAL_SETTINGS_KEYS.contains(&key.as_str()) {
                                let props: Vec<(&str, Value)> = GENERAL_SETTINGS_KEYS
                                    .iter()
                                    .map(|setting_key| {
                                        let enabled = snapshot
                                            .get(*setting_key)
                                            .map(|entry| entry.value == Value::Bool(true))
                                            .unwrap_or_else(|| {
                                                settings::definition(setting_key).ok().is_some_and(
                                                    |def| def.default == Value::Bool(true),
                                                )
                                            });
                                        (*setting_key, serde_json::json!(enabled))
                                    })
                                    .collect();
                                crate::telemetry::track("settings_changed", &props);
                            }
                        }
                        if matches!(key.as_str(), "app_icon" | "theme") {
                            this.apply_dock_icon(cx);
                        }
                        if latest {
                            this.desired.remove(&key);
                        } else {
                            this.flush(key, cx);
                        }
                    }
                    Err(error) => {
                        this.desired.remove(&key);
                        if key == "lock_app" {
                            crate::application::lock::save_failed(&value, cx);
                        }
                        if key == "ai_language" {
                            crate::i18n::set_locale(&this.text("ai_language"), cx);
                        }
                        cx.emit(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_advanced(&mut self, section: &'static str, cx: &mut Context<Self>) {
        if self.advanced.insert(section) {
            cx.notify();
        }
    }

    pub(super) fn advanced_open(&self) -> bool {
        self.advanced.contains(self.section)
    }

    pub(super) fn advanced_toggle(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let section = self.section;
        let label = crate::i18n::t_resolved("Advanced", cx);
        controls::disclosure(
            SharedString::from(format!("advanced-{section}")),
            label.text,
            self.advanced_open(),
            colors,
            cx.listener(move |this, _, _, cx| {
                if !this.advanced.remove(section) {
                    this.advanced.insert(section);
                }
                cx.notify();
            }),
        )
        .tab_index(0)
        .focus_visible(|style| style.text_color(colors.foreground).underline())
        .a11y_language(label.locale)
        .into_any_element()
    }

    pub fn select(&mut self, section: &'static str, cx: &mut Context<Self>) {
        if !self.active {
            self.active = true;
            self.watch(cx);
        }
        if self.section != section {
            self.menu = None;
            self.set_shortcut_capture(None, cx);
        }
        if section == "privacy" {
            self.lock_available = crate::platform::device_auth::available(cx);
        }
        if section == "dictation" {
            self.dictation_access_missing = missing_dictation_access();
        }
        if section == "todo" {
            self.load_ticket(cx);
        }
        if matches!(section, "meetings" | "dictation") && self.section != section {
            self.load_microphones(cx);
        }
        if section == "meetings" {
            self.load_camera_state(cx);
        }
        self.section = section;
        cx.notify();
    }

    fn apply_dock_icon(&mut self, cx: &mut Context<Self>) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let effect = crate::platform::system_settings::dock_icon(
            &self.text("app_icon"),
            &self.text("theme"),
            settings::is_dark(cx),
        );
        if let Err(error) = crate::platform::system_settings::apply_effect(effect, cx) {
            cx.emit(error);
        }
    }

    fn load_microphones(&mut self, cx: &mut Context<Self>) {
        let Some(request) = cx
            .try_global::<crate::meeting::MeetingServices>()
            .and_then(|services| services.capture.devices().ok())
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(devices)) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.microphones = devices.microphones;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn load_camera_state(&mut self, cx: &mut Context<Self>) {
        self.camera_load += 1;
        let load = self.camera_load;
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            self.camera_state = None;
            return;
        };
        let watermark = camera.watermark().clone();
        self.camera_state = Some(watermark.state());
        let Ok(reply) = self
            .runtime
            .service(move |_| async move { Ok(watermark.refreshed_state().await) })
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if let Ok(state) = reply.receive().await {
                let _ = this.update(cx, |this, cx| {
                    if this.camera_load == load {
                        this.camera_state = Some(state);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn set_camera_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        match camera.watermark().set_enabled(enabled) {
            Ok(state) => self.camera_state = Some(state),
            Err(error) => crate::application::toasts::localized_error(
                crate::i18n::message_resolved(&error.to_string(), cx),
                cx,
            ),
        }
        cx.notify();
    }

    fn set_camera_auto_switch(&mut self, auto_switch: bool, cx: &mut Context<Self>) {
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        match camera.watermark().set_auto_switch(auto_switch) {
            Ok(state) => self.camera_state = Some(state),
            Err(error) => crate::application::toasts::localized_error(
                crate::i18n::message_resolved(&error.to_string(), cx),
                cx,
            ),
        }
        cx.notify();
    }

    fn set_camera_background(&mut self, value: String, cx: &mut Context<Self>) {
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        match camera
            .watermark()
            .set_background(camera_background_from_value(&value))
        {
            Ok(state) => self.camera_state = Some(state),
            Err(error) => crate::application::toasts::localized_error(
                crate::i18n::message_resolved(&error.to_string(), cx),
                cx,
            ),
        }
        cx.notify();
    }

    fn add_camera_extension(&mut self, cx: &mut Context<Self>) {
        if self.camera_adding {
            return;
        }
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        self.camera_adding = true;
        let watermark = camera.watermark().clone();
        match self
            .runtime
            .service(move |_| async move { Ok(watermark.add_extension().await) })
        {
            Ok(reply) => {
                cx.spawn(async move |this, cx| {
                    let result = reply.receive().await;
                    let _ = this.update(cx, |this, cx| {
                        this.camera_adding = false;
                        match result {
                            Ok(state) => this.camera_state = Some(state),
                            Err(error) => crate::application::toasts::localized_error(
                                crate::i18n::service_error(&error, cx),
                                cx,
                            ),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(error) => {
                self.camera_adding = false;
                crate::application::toasts::localized_error(
                    crate::i18n::service_error(&error, cx),
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn allow_camera_access(&mut self, cx: &mut Context<Self>) {
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        self.camera_state = Some(camera.watermark().allow_camera());
        cx.notify();
    }

    fn open_camera_extension_settings(&mut self, cx: &mut Context<Self>) {
        let Some(camera) = crate::meeting::camera::CameraService::installed(cx) else {
            return;
        };
        if let Err(error) = camera.watermark().open_extension_settings() {
            crate::application::toasts::localized_error(
                crate::i18n::message_resolved(&error.to_string(), cx),
                cx,
            );
        }
    }

    fn camera_section_visible(&self) -> bool {
        self.camera_state
            .as_ref()
            .is_some_and(|state| matches!(state.availability, CameraAvailability::Available))
    }

    pub(super) fn camera_section(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.camera_section_visible() {
            self.close_disabled_menu("camera-background", false, window, cx);
            return None;
        }
        let state = self.camera_state.as_ref()?;
        let colors = theme(window);
        let enabled = state.prefs.enabled;
        let auto_switch = state.prefs.auto_switch;
        let background = camera_background_value(state.prefs.background);
        let switch_apps = state
            .automation
            .switches_camera
            .iter()
            .copied()
            .map(crate::meeting::camera::app_display_name)
            .collect::<Vec<_>>()
            .join(", ");

        let camera_title = crate::i18n::t_resolved("Anarlog Camera", cx);
        let mut rows: Vec<(AnyElement, Option<controls::RowToggle>)> = vec![(
            controls::setting_row(
                camera_title.text,
                None,
                false,
                controls::switch(
                    "switch-camera-watermark-enabled",
                    enabled,
                    true,
                    &colors,
                    cx.listener(move |this, _, _, cx| this.set_camera_enabled(!enabled, cx)),
                )
                .aria_label(camera_title.text),
                &colors,
            )
            .id("setting:camera-watermark-enabled")
            .a11y_language(camera_title.locale)
            .into_any_element(),
            Some((
                "camera-watermark-enabled",
                Box::new(cx.listener(move |this, _, _, cx| this.set_camera_enabled(!enabled, cx))),
            )),
        )];

        if enabled && state.extension != ExtensionSetup::Active {
            let detail: SharedString = match state.extension {
                ExtensionSetup::NeedsApproval => crate::i18n::t(
                    "Approve Anarlog Camera in System Settings under Login Items & Extensions.",
                    cx,
                )
                .into(),
                ExtensionSetup::Failed => {
                    let unknown = crate::i18n::t("unknown error", cx);
                    let failure = state.extension_failure.as_deref().unwrap_or(unknown);
                    crate::i18n::tf(
                        "macOS couldn't add the camera: {extensionFailure}",
                        &[("extensionFailure", failure)],
                        cx,
                    )
                    .into()
                }
                ExtensionSetup::NotAdded | ExtensionSetup::Active => {
                    crate::i18n::t("macOS asks you to approve the camera once.", cx).into()
                }
            };
            let action: AnyElement = if state.extension == ExtensionSetup::NeedsApproval {
                let open_settings = crate::i18n::t_resolved("Open System Settings", cx);
                crate::i18n::locale_scope(
                    "locale:camera-open-extension-settings",
                    open_settings.locale,
                    controls::outline_button(
                        "camera-open-extension-settings",
                        open_settings.text,
                        true,
                        &colors,
                        Some(Box::new(cx.listener(|this, _, _, cx| {
                            this.open_camera_extension_settings(cx)
                        }))),
                    ),
                )
                .into_any_element()
            } else {
                let label = crate::i18n::t_resolved(
                    if self.camera_adding {
                        "Adding…"
                    } else {
                        "Add camera"
                    },
                    cx,
                );
                crate::i18n::locale_scope(
                    "locale:camera-add-extension",
                    label.locale,
                    controls::outline_button(
                        "camera-add-extension",
                        label.text,
                        !self.camera_adding,
                        &colors,
                        Some(Box::new(
                            cx.listener(|this, _, _, cx| this.add_camera_extension(cx)),
                        )),
                    ),
                )
                .into_any_element()
            };
            let add_title = crate::i18n::t_resolved("Add Anarlog Camera to macOS", cx);
            rows.push((
                controls::setting_row(add_title.text, Some(detail), false, action, &colors)
                    .a11y_language(add_title.locale)
                    .into_any_element(),
                None,
            ));
        }

        if enabled && state.camera_access != CameraAccess::Allowed {
            let detail: SharedString = if state.camera_access == CameraAccess::Denied {
                crate::i18n::t(
                    "Turn on Anarlog Camera in System Settings under Privacy & Security, Camera.",
                    cx,
                )
                .into()
            } else {
                crate::i18n::t("Anarlog Camera needs your camera to show you.", cx).into()
            };
            let control: AnyElement = if state.camera_access == CameraAccess::NotAsked {
                let allow_label = crate::i18n::t_resolved("Allow camera", cx);
                crate::i18n::locale_scope(
                    "locale:camera-allow-access",
                    allow_label.locale,
                    controls::outline_button(
                        "camera-allow-access",
                        allow_label.text,
                        true,
                        &colors,
                        Some(Box::new(
                            cx.listener(|this, _, _, cx| this.allow_camera_access(cx)),
                        )),
                    ),
                )
                .into_any_element()
            } else {
                div().into_any_element()
            };
            let access_title = crate::i18n::t_resolved("Camera access", cx);
            rows.push((
                controls::setting_row(access_title.text, Some(detail), false, control, &colors)
                    .a11y_language(access_title.locale)
                    .into_any_element(),
                None,
            ));
        }

        if !switch_apps.is_empty() {
            let auto_switch_title = crate::i18n::t_resolved("Switch my camera automatically", cx);
            let auto_switch_detail = crate::i18n::tf(
                "When Anarlog records a call in {switchApps}, switch its camera to Anarlog Camera.",
                &[("switchApps", &switch_apps)],
                cx,
            );
            rows.push((
                controls::setting_row(
                    auto_switch_title.text,
                    Some(auto_switch_detail.into()),
                    false,
                    controls::switch(
                        "switch-camera-watermark-auto-switch",
                        enabled && auto_switch,
                        enabled,
                        &colors,
                        cx.listener(move |this, _, _, cx| {
                            this.set_camera_auto_switch(!auto_switch, cx)
                        }),
                    )
                    .aria_label(auto_switch_title.text),
                    &colors,
                )
                .id("setting:camera-watermark-auto-switch")
                .a11y_language(auto_switch_title.locale)
                .into_any_element(),
                enabled.then(|| {
                    let toggle = cx.listener(move |this, _, _, cx| {
                        this.set_camera_auto_switch(!auto_switch, cx)
                    });
                    (
                        "camera-watermark-auto-switch",
                        Box::new(toggle) as controls::Handler,
                    )
                }),
            ));
        }

        let background_label = crate::i18n::t_resolved("Background", cx);
        rows.push((
            controls::setting_row(
                background_label.text,
                None,
                true,
                self.dropdown_select(
                    "camera-background",
                    vec![
                        SelectOption::localized("none", crate::i18n::t_resolved("None", cx)),
                        SelectOption::localized("blur", crate::i18n::t_resolved("Blur", cx)),
                        SelectOption::localized("studio", crate::i18n::t_resolved("Studio", cx)),
                        SelectOption::localized("dusk", crate::i18n::t_resolved("Dusk", cx)),
                        SelectOption::localized(
                            "daylight",
                            crate::i18n::t_resolved("Daylight", cx),
                        ),
                    ],
                    background,
                    background_label,
                    enabled,
                    false,
                    controls::CONTROL_WIDTH,
                    |this, value, cx| this.set_camera_background(value, cx),
                    window,
                    cx,
                ),
                &colors,
            )
            .a11y_language(background_label.locale)
            .into_any_element(),
            None,
        ));

        let section_title = crate::i18n::t_resolved("Camera", cx);
        Some(
            div()
                .id("settings-camera-watermark")
                .flex()
                .flex_col()
                .child(controls::section_title(section_title).mb_4())
                .child(controls::settings_group("camera-settings", rows, &colors))
                .into_any_element(),
        )
    }

    pub(super) fn toggle_lock(&mut self, next: bool, cx: &mut Context<Self>) {
        use crate::platform::device_auth;
        self.lock_available = crate::application::lock::refresh_availability(cx);
        if !self.lock_available || self.authenticating {
            cx.notify();
            return;
        }
        self.authenticating = true;
        let reply = device_auth::authenticate(device_auth::CHANGE_LOCK_SETTINGS, cx);
        cx.spawn(async move |this, cx| {
            let authenticated = reply.await.unwrap_or(false);
            let _ = this.update(cx, |this, cx| {
                this.authenticating = false;
                if authenticated {
                    this.set("lock_app", Value::Bool(next), cx);
                    if next {
                        crate::application::lock::turn_on(cx);
                    } else {
                        crate::application::lock::cancel_turn_on(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn suspend(&mut self, cx: &mut gpui::App) {
        self.active = false;
        self.menu = None;
        self.cancellation.cancel();
        self.set_shortcut_capture(None, cx);
    }

    pub fn cancel_shortcut_capture(&mut self, cx: &mut Context<Self>) {
        if self.shortcut_capture.is_some() {
            self.set_shortcut_capture(None, cx);
            cx.notify();
        }
    }

    pub(super) fn set_shortcut_capture(
        &mut self,
        capture: Option<ShortcutCapture>,
        cx: &mut gpui::App,
    ) {
        self.shortcut_capture = capture;
        let capturing = capture.is_some();
        if let Some(status) = crate::dictation::DictationStatus::global(cx) {
            status.update(cx, |status, cx| {
                status.set_capturing_shortcut(capturing, cx)
            });
        }
        if let Some(status) = crate::recording_shortcut::RecordingShortcutStatus::global(cx) {
            status.update(cx, |status, cx| {
                status.set_capturing_shortcut(capturing, cx)
            });
        }
    }

    pub fn has_unsaved(&self, _: &gpui::App) -> bool {
        !self.desired.is_empty()
    }

    pub(super) fn switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        detail: Option<&'static str>,
        enabled: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.gated_switch_row(key, title, detail, true, enabled, colors, cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn gated_switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        detail: Option<&'static str>,
        allowed: bool,
        enabled: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checked = self.flag(key);
        controls::locked_setting_row(
            title.text,
            detail.map(Into::into),
            self.lock_note(key, cx),
            false,
            controls::switch(
                SharedString::from(format!("switch-{key}")),
                allowed && checked,
                allowed && enabled && self.writable(key),
                colors,
                cx.listener(move |this, _, _, cx| this.set(key, Value::Bool(!checked), cx)),
            )
            .aria_label(title.text),
            colors,
        )
        .id(SharedString::from(format!("setting:{key}")))
        .a11y_language(title.locale)
        .into_any_element()
    }

    pub(super) fn grouped_switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        detail: Option<&'static str>,
        enabled: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<controls::RowToggle>) {
        self.grouped_gated_switch_row(key, title, detail, true, enabled, colors, cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn grouped_gated_switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        detail: Option<&'static str>,
        allowed: bool,
        enabled: bool,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<controls::RowToggle>) {
        let checked = self.flag(key);
        let toggle = (allowed && enabled && self.writable(key)).then(|| {
            let toggle =
                cx.listener(move |this, _, _, cx| this.set(key, Value::Bool(!checked), cx));
            (key, Box::new(toggle) as controls::Handler)
        });
        (
            self.gated_switch_row(key, title, detail, allowed, enabled, colors, cx),
            toggle,
        )
    }

    pub(super) fn grouped_inverted_switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<controls::RowToggle>) {
        let on = !self.flag(key);
        let toggle = self.writable(key).then(|| {
            let toggle = cx.listener(move |this, _, _, cx| this.set(key, Value::Bool(on), cx));
            (key, Box::new(toggle) as controls::Handler)
        });
        (self.inverted_switch_row(key, title, colors, cx), toggle)
    }

    pub(super) fn inverted_switch_row(
        &self,
        key: &'static str,
        title: crate::i18n::LocalizedText,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on = !self.flag(key);
        controls::locked_setting_row(
            title.text,
            None,
            self.lock_note(key, cx),
            false,
            controls::switch(
                SharedString::from(format!("switch-{key}")),
                on,
                self.writable(key),
                colors,
                cx.listener(move |this, _, _, cx| this.set(key, Value::Bool(on), cx)),
            )
            .aria_label(title.text),
            colors,
        )
        .id(SharedString::from(format!("setting:{key}")))
        .a11y_language(title.locale)
        .into_any_element()
    }

    pub(super) fn close_disabled_menu(
        &self,
        id: &'static str,
        enabled: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !enabled && self.menu == Some(id) {
            cx.defer_in(window, move |this, _, cx| {
                if this.menu == Some(id) {
                    this.menu = None;
                    cx.notify();
                }
            });
        }
    }

    pub(super) fn close_menu(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if let Some(opener) = self.menu_opener.take() {
            opener.focus(window, cx);
        }
        self.menu_closed_by = Some((
            key.to_owned(),
            cx.background_executor().now(),
            KEY_REPEAT_DELAY,
        ));
        cx.stop_propagation();
        cx.notify();
    }

    fn still_closing_menu(&mut self, event: &KeyDownEvent, cx: &Context<Self>) -> bool {
        let now = cx.background_executor().now();
        if let Some((key, seen, repeats_within)) = &mut self.menu_closed_by
            && *key == event.keystroke.key
            && (event.is_held || now.duration_since(*seen) < *repeats_within)
        {
            *seen = now;
            *repeats_within = KEY_REPEAT_DELAY;
            return true;
        }
        self.menu_closed_by = None;
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dropdown_select(
        &self,
        id: &'static str,
        options: Vec<SelectOption>,
        selected: &str,
        placeholder: crate::i18n::LocalizedText,
        enabled: bool,
        searchable: bool,
        width: f32,
        on_select: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let selected_option = options
            .iter()
            .find(|option| option.value.as_ref() == selected);
        let label = selected_option.map(|option| match &option.detail {
            Some(detail) if searchable => format!("{} ({detail})", option.label).into(),
            _ => option.label.clone(),
        });
        self.close_disabled_menu(id, enabled, window, cx);
        let open = enabled && self.menu == Some(id);
        let focus = window
            .use_keyed_state(SharedString::from(format!("{id}-trigger")), cx, |_, cx| {
                cx.focus_handle().tab_index(0).tab_stop(true)
            })
            .read(cx)
            .clone();
        let languages = id == "ai_language";
        let current = label.clone();
        let menu_id = SharedString::from(format!("{id}-menu"));
        let connection =
            (open && languages).then(|| controls::connection(menu_id.clone(), window, cx));
        let trigger = controls::select_trigger(id, label, placeholder.text, enabled, &colors)
            .aria_label(placeholder.text)
            .aria_expanded(open)
            .when(connection.is_some(), |view| view.opacity(0.))
            .when(enabled, |view| {
                let ringed = matches!(id, "ai_language" | "timezone" | "week_start" | "theme");
                let view = view.track_focus(&focus).when(ringed, |view| {
                    view.focus_visible(|style| style.bg(colors.accent).border_color(colors.ring))
                });
                let open_menu = move |this: &mut Self, cx: &mut Context<Self>| {
                    this.menu = Some(id);
                    this.menu_opener = Some(focus.clone());
                    this.language_highlight = None;
                    this.language_scroll = gpui::ScrollHandle::new();
                    if searchable {
                        let placeholder = crate::i18n::t("Search...", cx);
                        this.menu_search.update(cx, |search, cx| {
                            search.set_placeholder(placeholder);
                            search.set_text(String::new(), cx);
                        });
                    }
                    cx.notify();
                };
                view.on_click(cx.listener({
                    let open_menu = open_menu.clone();
                    move |this, _, _, cx| open_menu(this, cx)
                }))
                .a11y_press(cx, move |this, _, cx| open_menu(this, cx))
            });
        let trigger = crate::i18n::locale_scope(
            SharedString::from(format!("locale:{id}-trigger")),
            placeholder.locale,
            trigger,
        );
        let on_select: OnSelect = Rc::new(on_select);
        let query = self.menu_search.read(cx).buffer.text.clone();
        let highlight = self
            .language_highlight
            .as_ref()
            .filter(|_| open && languages);
        let highlighted_option = options
            .iter()
            .find(|option| Some(&option.value) == highlight)
            .map(|option| (option.label.clone(), option.locale));
        let menu = open.then(|| {
            let visible = options
                .into_iter()
                .filter(|option| !searchable || option.matches(&query))
                .collect::<Vec<_>>();
            let empty = visible.is_empty();
            let above = connection.is_some_and(|connection| connection.above);
            let panel = match connection {
                Some(connection) => controls::connected_panel(
                    connection,
                    current,
                    placeholder.text,
                    &colors,
                    cx.listener(|this, _, _, cx| {
                        this.menu = None;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
                None => controls::menu_panel(&colors).when(searchable, |view| view.w(px(width))),
            };
            panel
                .debug_selector(move || format!("{id}-menu"))
                .when(searchable, |view| {
                    view.child(
                        div()
                            .flex_shrink_0()
                            .h(px(36.))
                            .px_2()
                            .when_else(
                                above,
                                |view| view.mt_1().border_t_1(),
                                |view| view.mb_1().border_b_1(),
                            )
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_color(colors.border)
                            .text_sm()
                            .child(controls::icon(
                                "Search01Icon.svg",
                                16.,
                                colors.muted_foreground,
                            ))
                            .child(div().flex_1().h(px(20.)).child(controls::localized_input(
                                &self.menu_search,
                                crate::i18n::t_resolved("Search...", cx).locale,
                            ))),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("{id}-options")))
                        .when(languages, |view| view.track_scroll(&self.language_scroll))
                        .max_h(px(250.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .when(empty, |view| {
                            let no_results = crate::i18n::t_resolved("No results found.", cx);
                            view.child(
                                div()
                                    .id("no-results")
                                    .a11y_text(no_results.text)
                                    .a11y_language(no_results.locale)
                                    .px_2()
                                    .py(px(6.))
                                    .text_sm()
                                    .text_color(colors.muted_foreground)
                                    .child(no_results.text),
                            )
                        })
                        .children(visible.into_iter().map(|option| {
                            let value = option.value.to_string();
                            let locale = option.locale;
                            let on_select = on_select.clone();
                            let highlighted = Some(&option.value) == highlight;
                            let item_id = SharedString::from(format!("{id}-{value}"));
                            let locale_id = SharedString::from(format!("locale:{id}-{value}"));
                            let item = if searchable {
                                controls::command_item(
                                    item_id,
                                    option.label,
                                    option.detail,
                                    value == selected,
                                    &colors,
                                )
                            } else {
                                controls::menu_item(
                                    item_id,
                                    option.label,
                                    option.detail,
                                    value == selected,
                                    &colors,
                                )
                            };
                            let item = item
                                .when(languages, |item| item.pl_2().pr(px(6.)))
                                .when(highlighted, |item| item.bg(colors.accent));
                            let item = item.on_click(cx.listener(move |this, _, _, cx| {
                                this.menu = None;
                                on_select(this, value.clone(), cx);
                                cx.notify();
                            }));
                            crate::i18n::locale_scope(locale_id, locale, item)
                        })),
                )
        });
        div()
            .relative()
            .w_full()
            .child(trigger)
            .when_some(highlighted_option, |view, (label, locale)| {
                view.child(
                    div()
                        .id("language-highlight")
                        .a11y_status_language(label, false, locale),
                )
            })
            .child(controls::placed_dropdown(
                menu_id,
                menu,
                match connection {
                    Some(connection) => controls::Placement::Over {
                        above: connection.above,
                    },
                    None if width > controls::CONTROL_WIDTH => controls::Placement::BelowEnd,
                    None => controls::Placement::BelowStart,
                },
                searchable.then(|| self.menu_search.read(cx).focus_handle(cx)),
                |this: &mut Self| this.menu = None,
                window,
                cx,
            ))
            .into_any_element()
    }
}

fn camera_background_value(background: CameraBackground) -> &'static str {
    match background {
        CameraBackground::None => "none",
        CameraBackground::Blur => "blur",
        CameraBackground::Scene {
            scene: CameraScene::Studio,
        } => "studio",
        CameraBackground::Scene {
            scene: CameraScene::Dusk,
        } => "dusk",
        CameraBackground::Scene {
            scene: CameraScene::Daylight,
        } => "daylight",
    }
}

fn camera_background_from_value(value: &str) -> CameraBackground {
    match value {
        "blur" => CameraBackground::Blur,
        "studio" => CameraBackground::Scene {
            scene: CameraScene::Studio,
        },
        "dusk" => CameraBackground::Scene {
            scene: CameraScene::Dusk,
        },
        "daylight" => CameraBackground::Scene {
            scene: CameraScene::Daylight,
        },
        _ => CameraBackground::None,
    }
}

#[cfg(target_os = "macos")]
fn missing_dictation_access() -> Vec<crate::platform::permissions::Permission> {
    use crate::platform::permissions::{NativePermissions, Permission, Status};
    let permissions = NativePermissions::new(std::sync::Arc::new(anlg_audio_actual::ActualAudio));
    [Permission::Microphone, Permission::Accessibility]
        .into_iter()
        .filter(|permission| matches!(permissions.check(*permission), Status::Denied(_)))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn missing_dictation_access() -> Vec<crate::platform::permissions::Permission> {
    Vec::new()
}

impl Drop for PreferencesView {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl Render for PreferencesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let unknown = !self.loaded() && (self.status.is_some() || self.section != "shortcuts");
        let page = match self.section {
            _ if unknown => {
                let loading = crate::i18n::t_resolved("Loading...", cx);
                div()
                    .when(self.status.is_none(), |view| {
                        view.child(
                            div()
                                .id("settings-loading")
                                .a11y_status(loading.text, false)
                                .a11y_language(loading.locale)
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(loading.text),
                        )
                    })
                    .into_any_element()
            }
            "app" => self.general(window, cx),
            "notifications" => self.notifications(window, cx),
            "shortcuts" => self.shortcuts(window, cx),
            "meetings" => self.meetings(window, cx),
            "privacy" => self.privacy(window, cx),
            "dictation" => self.dictation(window, cx),
            "transcription" => self.vocabulary(window, cx),
            "todo" => self.ticket(window, cx),
            _ => div().into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .capture_key_up(cx.listener(|this, event: &KeyUpEvent, _, cx| {
                if let Some((key, seen, repeats_within)) = &mut this.menu_closed_by
                    && *key == event.keystroke.key
                {
                    *seen = cx.background_executor().now();
                    *repeats_within = KEY_REPEAT_GAP;
                }
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.still_closing_menu(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                let stroke = &event.keystroke;
                if this.shortcut_capture.is_none()
                    && stroke.key == "tab"
                    && !stroke.modifiers.control
                    && !stroke.modifiers.alt
                    && !stroke.modifiers.platform
                    && !stroke.modifiers.function
                {
                    if this.menu.is_some() {
                        let search = this.menu_search.read(cx);
                        if search.buffer.marked.is_none()
                            || !search.focus_handle(cx).is_focused(window)
                        {
                            this.close_menu("tab", window, cx);
                        }
                        return;
                    }
                    if stroke.modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.menu.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .when_some(self.status.clone(), |view, status| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(colors.alert_foreground)
                        .child(status),
                )
            })
            .child(page)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use desktop_runtime::Profile;
    use gpui::{AppContext, TestAppContext};

    use super::*;

    fn settle(cx: &mut TestAppContext, done: impl Fn(&mut TestAppContext) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("settings view did not settle");
    }

    fn start_runtime(cx: &mut TestAppContext) -> (tempfile::TempDir, RuntimeHandle) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        (directory, runtime)
    }

    fn execute(runtime: &RuntimeHandle, sql: &'static str) {
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map(|_| ())
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn take_every_watch(runtime: &RuntimeHandle) -> Vec<desktop_runtime::QueryWatch> {
        let watches = (0..desktop_runtime::MAX_WATCHES)
            .map(|_| {
                let reply = runtime.watch_query("SELECT 1".into(), vec![]).unwrap();
                futures::executor::block_on(reply.receive()).unwrap()
            })
            .collect();
        let refused = settings::watch(runtime).unwrap();
        assert!(matches!(
            futures::executor::block_on(refused.receive()),
            Err(ServiceError::Busy)
        ));
        watches
    }

    fn stored_flag(runtime: &RuntimeHandle, key: &str) -> Value {
        let reply = settings::read(runtime).unwrap();
        let rows = futures::executor::block_on(reply.receive()).unwrap();
        settings::decode(&rows).unwrap()[key].value.clone()
    }

    #[gpui::test]
    fn settings_show_and_save_real_values_while_every_watch_is_taken(cx: &mut TestAppContext) {
        let (_directory, runtime) = start_runtime(cx);
        execute(
            &runtime,
            "INSERT INTO app_settings (id, value_json) VALUES
             ('consent_auto_send_chat', 'true'), ('auto_stop_meetings', 'false')",
        );
        let watches = take_every_watch(&runtime);

        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        view.update(cx, |view, cx| {
            assert_eq!(view.status, None);
            assert!(view.flag("consent_auto_send_chat"));
            assert!(!view.flag("auto_stop_meetings"));
            assert!(view.writable("consent_auto_send_chat"));
            view.set("consent_auto_send_chat", Value::Bool(false), cx);
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        assert!(!view.read_with(cx, |view, _| view.flag("consent_auto_send_chat")));
        assert_eq!(stored_flag(&runtime, "consent_auto_send_chat"), false);

        view.update(cx, |view, cx| {
            view.suspend(cx);
            view.select("meetings", cx);
            view.set("consent_auto_send_chat", Value::Bool(true), cx);
        });
        cx.executor().advance_clock(WATCH_RETRY);
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| {
                assert!(view.flag("consent_auto_send_chat"));
                !view.has_unsaved(cx)
            })
        });
        assert_eq!(stored_flag(&runtime, "consent_auto_send_chat"), true);

        execute(
            &runtime,
            "UPDATE app_settings SET value_json = 'true' WHERE id = 'auto_stop_meetings'",
        );
        cx.executor().advance_clock(WATCH_RETRY);
        settle(cx, |cx| {
            view.read_with(cx, |view, _| view.flag("auto_stop_meetings"))
        });

        for watch in watches {
            futures::executor::block_on(watch.unsubscribe()).unwrap();
        }
        cx.executor().advance_clock(WATCH_RETRY);
        cx.run_until_parked();
        execute(
            &runtime,
            "UPDATE app_settings SET value_json = 'false' WHERE id = 'auto_stop_meetings'",
        );
        settle(cx, |cx| {
            view.read_with(cx, |view, _| !view.flag("auto_stop_meetings"))
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn unreadable_settings_show_no_controls_until_they_load(cx: &mut TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (_directory, runtime) = start_runtime(cx);
        execute(
            &runtime,
            "INSERT INTO app_settings (id, value_json)
             VALUES ('auto_summary_prompt', printf('\"%.*c\"', 600000, 'x'))",
        );
        let _watches = take_every_watch(&runtime);

        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        settle(cx, |cx| view.read_with(cx, |view, _| view.status.is_some()));
        let shown = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("settings-whats-new").is_some()
        };
        assert!(!shown(cx));
        assert!(!view.read_with(cx, |view, _| view.loaded()));

        execute(
            &runtime,
            "DELETE FROM app_settings WHERE id = 'auto_summary_prompt'",
        );
        cx.executor().advance_clock(WATCH_RETRY);
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        view.read_with(cx, |view, _| assert_eq!(view.status, None));
        assert!(shown(cx));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn rapid_changes_to_one_setting_persist_the_last_value(cx: &mut TestAppContext) {
        let (_directory, runtime) = start_runtime(cx);
        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));

        view.update(cx, |view, cx| {
            for value in [true, false, true] {
                view.set("use_24_hour_time", Value::Bool(value), cx);
            }
            assert!(view.flag("use_24_hour_time"));
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });

        view.read_with(cx, |view, _| assert_eq!(view.status, None));
        let stored = futures::executor::block_on(async {
            let watch = settings::watch(&runtime).unwrap().receive().await.unwrap();
            let snapshot = settings::decode(&watch.snapshots.borrow().rows).unwrap();
            watch.unsubscribe().await.unwrap();
            snapshot
        });
        assert_eq!(stored["use_24_hour_time"].value, Value::Bool(true));
        assert_eq!(stored["use_24_hour_time"].source, "Synced");

        let reported = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let reported = reported.clone();
            cx.subscribe(&view, move |_, error: &ServiceError, _| {
                reported.borrow_mut().push(error.to_string())
            })
        });
        view.update(cx, |view, cx| {
            view.set("cloud_sync_enabled", Value::Bool(true), cx)
        });
        cx.run_until_parked();
        assert_eq!(reported.borrow().len(), 1);
        view.read_with(cx, |view, _| assert_eq!(view.status, None));
        #[cfg(target_os = "macos")]
        verify_shared_screen_toggle(&view, cx);
        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[cfg(target_os = "macos")]
    fn verify_shared_screen_toggle(view: &Entity<PreferencesView>, cx: &mut TestAppContext) {
        use crate::platform::system_settings::{Effect, Installed, SystemSettings};
        use crate::test_support::wait_until;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct AccessRequested(AtomicBool);
        impl SystemSettings for AccessRequested {
            fn apply(&self, effect: Effect) -> desktop_runtime::Result<()> {
                if effect == Effect::RequestScreenRecording {
                    self.0.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let requested = Arc::new(AccessRequested(AtomicBool::new(false)));
        cx.update(|cx| cx.set_global(Installed(requested.clone())));
        let key = "capture_shared_screens";
        view.update(cx, |view, cx| {
            view.set(key, Value::Bool(true), cx);
            view.set(key, Value::Bool(false), cx);
        });
        wait_until(cx.executor(), "the queued disable to save", || {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        assert!(!requested.0.load(Ordering::SeqCst));
        assert!(!view.read_with(cx, |view, _| view.flag(key)));

        view.update(cx, |view, cx| view.set(key, Value::Bool(true), cx));
        wait_until(cx.executor(), "the explicit enable to save", || {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        assert!(requested.0.load(Ordering::SeqCst));
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn turning_microphone_detection_off_closes_its_open_delay_menu(cx: &mut TestAppContext) {
        cx.update(crate::ui::theme::UiFonts::init);
        let (_directory, runtime) = start_runtime(cx);
        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| {
            view.select("meetings", cx);
            view.open_advanced("meetings", cx);
            view.menu = Some("mic_active_threshold");
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("mic_active_threshold-menu").is_some());

        view.update(cx, |view, cx| {
            view.set("notification_detect", Value::Bool(false), cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("mic_active_threshold-menu").is_none());
        assert_eq!(view.read_with(cx, |view, _| view.menu), None);

        view.update(cx, |view, cx| {
            view.set("notification_detect", Value::Bool(true), cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("mic_active_threshold-menu").is_none());

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    fn an_app_to_ignore_can_be_picked_at_the_bottom_of_the_window(cx: &mut TestAppContext) {
        use crate::meeting::automation::{self, MeetingAutomation, apps::MicApp};

        cx.update(crate::ui::theme::UiFonts::init);
        let (_directory, runtime) = start_runtime(cx);
        let mut platform = automation::tests::Recorder::default();
        platform.installed = vec![
            MicApp::new("synthetic.pine", "Pine Browser"),
            MicApp::new("synthetic.opal", "Opal Music"),
        ];
        cx.update(|cx| cx.set_global(automation::Installed(Arc::new(platform))));
        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        let _automation = cx.update(|window, cx| {
            cx.new(|cx| MeetingAutomation::new(runtime.clone(), None, window, cx))
        });
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        let window = gpui::size(px(923.), px(604.));
        cx.simulate_resize(window);
        view.update(cx, |view, cx| {
            view.select("meetings", cx);
            view.open_advanced("meetings", cx);
            view.menu = Some("excluded-apps");
        });
        settle(cx, |cx| !cx.update(automation::installed_apps).is_empty());
        cx.simulate_input("pine");
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let menu = cx.debug_bounds("excluded-apps-menu").unwrap();
        assert!(
            menu.top() >= px(0.) && menu.bottom() <= window.height,
            "{menu:?} is outside the {window:?} window"
        );
        cx.simulate_click(
            gpui::point(menu.center().x, menu.bottom() - px(20.)),
            gpui::Modifiers::default(),
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.text("ignored_platforms"), r#"["synthetic.pine"]"#);
            assert_eq!(view.menu, None);
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn typed_language_sits_on_the_chips_line_not_below_it(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| {
            view.select("app", cx);
            view.set("spoken_languages", Value::String(r#"["ko"]"#.into()), cx);
            view.spoken_input
                .update(cx, |input, cx| input.set_text("x".into(), cx));
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let chip = cx.debug_bounds("spoken-language-ko").unwrap();
        let input = view.read_with(cx, |view, _| view.spoken_input.clone());
        let line = input
            .update_in(cx, |input, window, cx| {
                input.bounds_for_range(0..1, chip, window, cx)
            })
            .unwrap();
        assert!(
            (line.center().y - chip.center().y).abs() < px(0.5),
            "typed text {line:?} is off the chip's centre {chip:?}"
        );
        assert_eq!(line.size.height, chip.size.height);

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn managed_setting_is_locked_and_labelled(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let reply = runtime
            .submit(|services| async move {
                for table in ["app_settings", "managed_app_settings"] {
                    services
                        .executor
                        .execute(
                            format!("INSERT OR REPLACE INTO {table} (id, value_json) VALUES ('automatic_updates', 'false')"),
                            vec![],
                        )
                        .await
                        .map_err(|error| ServiceError::Failed(error.to_string().into()))?;
                }
                Ok(())
            })
            .unwrap();
        futures::executor::block_on(reply.receive()).unwrap();
        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));

        view.read_with(cx, |view, cx| {
            assert!(!view.writable("automatic_updates"));
            assert!(view.lock_note("automatic_updates", cx).is_some());
            assert!(view.writable("autostart"));
            assert!(view.lock_note("autostart", cx).is_none());
        });
        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn leaving_settings_while_recording_a_shortcut_resumes_global_shortcuts(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let dictation_status = cx.update(crate::dictation::DictationStatus::install);
        let recording_status =
            cx.update(crate::recording_shortcut::RecordingShortcutStatus::install);
        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        view.update(cx, |view, cx| {
            view.set_shortcut_capture(Some(ShortcutCapture::Recording), cx)
        });
        assert!(dictation_status.read_with(cx, |status, _| status.capturing_shortcut));
        assert!(recording_status.read_with(cx, |status, _| status.capturing_shortcut));
        cx.update(|_| drop(view));
        assert!(!dictation_status.read_with(cx, |status, _| status.capturing_shortcut));
        assert!(!recording_status.read_with(cx, |status, _| status.capturing_shortcut));

        cx.update(crate::ui::theme::UiFonts::init);
        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select("shortcuts", cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update_in(cx, |view, window, cx| {
            view.set_shortcut_capture(Some(ShortcutCapture::Recording), cx);
            view.recording_shortcut_focus.focus(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(recording_status.read_with(cx, |status, _| status.capturing_shortcut));
        cx.simulate_keystrokes("tab");
        assert_eq!(view.read_with(cx, |view, _| view.shortcut_capture), None);
        assert!(!dictation_status.read_with(cx, |status, _| status.capturing_shortcut));
        assert!(!recording_status.read_with(cx, |status, _| status.capturing_shortcut));

        view.update(cx, |view, cx| {
            view.save_recording_shortcut("Control+Alt+KeyR".into(), cx)
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        let capture = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            view.update_in(cx, |view, window, cx| {
                view.toggle_shortcut_capture(ShortcutCapture::Recording, window, cx)
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let focused = |cx: &mut gpui::VisualTestContext| {
            view.update_in(cx, |view, window, _| {
                (
                    view.recording_shortcut_focus.is_focused(window),
                    view.recorder_focus[0].is_focused(window),
                )
            })
        };
        let capturing = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| view.shortcut_capture) == Some(ShortcutCapture::Recording)
        };

        capture(cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(focused(cx), (false, true), "Tab reaches the clear button");
        assert!(capturing(cx));
        assert!(recording_status.read_with(cx, |status, _| status.capturing_shortcut));
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(focused(cx), (true, false), "Shift-Tab returns to the field");
        assert!(capturing(cx));
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("tab");
        assert_eq!(
            focused(cx),
            (true, false),
            "Tab past the last button ends capture"
        );
        assert!(!capturing(cx));
        assert!(!recording_status.read_with(cx, |status, _| status.capturing_shortcut));

        capture(cx);
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("escape");
        assert_eq!(
            focused(cx),
            (true, false),
            "Escape on a button ends capture"
        );
        assert!(!capturing(cx));

        capture(cx);
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.text("recording_shortcut"), "");
            assert_eq!(view.shortcut_capture, None);
        });
        assert_eq!(
            focused(cx),
            (true, false),
            "focus returns to the shortcut button"
        );

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn recording_shortcut_settings_validate_rebind_and_clear_persisted_value(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            crate::application::toasts::install(cx);
        });
        let invalid = |cx: &gpui::App| {
            crate::application::toasts::is_showing(
                super::super::pages::RECORDING_SHORTCUT_INVALID,
                cx,
            )
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));

        view.read_with(cx, |view, _| {
            assert_eq!(view.text("recording_shortcut"), "")
        });

        view.update(cx, |view, cx| {
            view.save_recording_shortcut("Control+Alt+KeyR".into(), cx)
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text("recording_shortcut"), "Control+Alt+KeyR");
            assert!(!invalid(cx));
        });

        view.update(cx, |view, cx| {
            view.save_recording_shortcut("KeyR".into(), cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text("recording_shortcut"), "Control+Alt+KeyR");
            assert!(invalid(cx));
        });

        view.update(cx, |view, cx| view.clear_recording_shortcut(cx));
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text("recording_shortcut"), "");
            assert!(!invalid(cx));
        });

        view.update(cx, |view, cx| {
            view.set("dictation_enabled", Value::Bool(true), cx);
            view.set(
                "dictation_shortcut",
                Value::String("Control+Alt+Space".into()),
                cx,
            );
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        view.update(cx, |view, cx| {
            view.save_recording_shortcut("Control+Alt+Space".into(), cx)
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text("recording_shortcut"), "Control+Alt+Space");
            assert!(!invalid(cx));
        });

        view.update(cx, |view, cx| {
            view.save_recording_shortcut("Control+Alt+KeyR".into(), cx)
        });
        settle(cx, |cx| {
            view.read_with(cx, |view, cx| !view.has_unsaved(cx))
        });
        cx.update(|cx| {
            crate::product::account::set(
                crate::product::account::Account {
                    user: Some(crate::product::account::User {
                        id: "user-1".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(crate::product::account::Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        subscription_status: Some("active".into()),
                        ..crate::product::account::Claims::default()
                    }),
                    ..crate::product::account::Account::default()
                },
                cx,
            );
        });
        view.update(cx, |view, cx| {
            view.save_recording_shortcut("Control+Alt+Space".into(), cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.text("recording_shortcut"), "Control+Alt+KeyR");
            assert!(invalid(cx));
        });

        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    struct FakeAuth(bool);

    impl crate::platform::device_auth::DeviceAuth for FakeAuth {
        fn available(&self) -> bool {
            true
        }

        fn authenticate(&self, _: &str) -> futures::channel::oneshot::Receiver<bool> {
            let (sender, receiver) = futures::channel::oneshot::channel();
            let _ = sender.send(self.0);
            receiver
        }
    }

    #[gpui::test]
    fn app_lock_changes_only_after_device_authentication(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view = cx.new(|cx| PreferencesView::new(runtime.clone(), None, cx));
        settle(cx, |cx| view.read_with(cx, |view, _| view.loaded()));

        for (approved, expected) in [(false, false), (true, true)] {
            cx.update(|cx| {
                cx.set_global(crate::platform::device_auth::Installed(Arc::new(FakeAuth(
                    approved,
                ))))
            });
            view.update(cx, |view, cx| view.toggle_lock(true, cx));
            settle(cx, |cx| {
                view.read_with(cx, |view, cx| !view.authenticating && !view.has_unsaved(cx))
            });
            view.read_with(cx, |view, _| assert_eq!(view.flag("lock_app"), expected));
        }
        drop(view);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn camera_section_hides_when_unavailable_and_persists_prefs_when_bundled(
        cx: &mut TestAppContext,
    ) {
        use anlg_camera_watermark_core::CameraWatermark;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let unavailable = CameraWatermark::new(
            Some(directory.path().join("camera-unavailable.json")),
            None,
            directory.path().join("agent-none"),
            Arc::new(|_| {}),
        );
        cx.update(|cx| {
            crate::meeting::camera::CameraService::install(
                cx,
                crate::meeting::camera::CameraService::from_watermark(unavailable),
            );
        });
        let (view, cx) =
            cx.add_window_view(|_, cx| PreferencesView::new(runtime.clone(), None, cx));
        view.update(cx, |view, cx| view.select("meetings", cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(!view.camera_section_visible());
        });

        #[cfg(target_os = "macos")]
        {
            let prefs_path = directory.path().join("camera-available.json");
            let fake_helper = directory.path().join("anarlog-camera");
            std::fs::write(&fake_helper, "#!/bin/sh\nexit 0\n").unwrap();
            let available = CameraWatermark::new(
                Some(prefs_path.clone()),
                Some(fake_helper),
                directory.path().join("agent-ok"),
                Arc::new(|_| {}),
            );
            cx.update(|_, cx| {
                crate::meeting::camera::CameraService::install(
                    cx,
                    crate::meeting::camera::CameraService::from_watermark(available),
                );
            });
            view.update(cx, |view, cx| {
                view.load_camera_state(cx);
                view.set_camera_auto_switch(true, cx);
                view.set_camera_background("studio".into(), cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(view.camera_section_visible());
                let state = view.camera_state.as_ref().unwrap();
                assert!(state.prefs.auto_switch);
                assert_eq!(
                    state.prefs.background,
                    CameraBackground::Scene {
                        scene: CameraScene::Studio
                    }
                );
            });
            let persisted = std::fs::read_to_string(&prefs_path).unwrap();
            assert!(persisted.contains("\"auto_switch\": true"));
            assert!(persisted.contains("\"studio\""));
        }

        for (raw, expected) in [
            ("none", CameraBackground::None),
            ("blur", CameraBackground::Blur),
            (
                "studio",
                CameraBackground::Scene {
                    scene: CameraScene::Studio,
                },
            ),
            (
                "dusk",
                CameraBackground::Scene {
                    scene: CameraScene::Dusk,
                },
            ),
            (
                "daylight",
                CameraBackground::Scene {
                    scene: CameraScene::Daylight,
                },
            ),
        ] {
            assert_eq!(camera_background_from_value(raw), expected);
            assert_eq!(camera_background_value(expected), raw);
        }

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
