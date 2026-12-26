use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use desktop_runtime::ServiceError;
use gpui::{Context, SharedString, Window};
use serde_json::{Value, json};

use super::{ApplicationView, toasts};
use crate::{
    contracts::ProductRoute,
    meeting::{capture::ALREADY_RECORDING, config::Setup},
    platform::tray::UpdateMenu,
    product::settings::{self, Snapshot},
};

const DISMISSALS_KEY: &str = "gpui_toast_dismissals";
const CAPTURE_SETUP_TOAST: &str = "capture-setup";
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const RESTART_COUNTDOWN: Duration = Duration::from_secs(3);
const AUTOMATIC_RESTART_COUNTDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Notifications {
    preferences: Option<Arc<Snapshot>>,
    shown: Option<(Notice, String)>,
    session_dismissed: HashSet<String>,
    stored: Option<Stored>,
    update_failed: bool,
    downloading: bool,
    downloads: Vec<(String, u8)>,
    pub(super) updated: Option<&'static str>,
    pub(super) restart_held: Option<Arc<str>>,
}

#[derive(Clone, Default, Debug, PartialEq)]
struct Stored {
    dismissed: Vec<String>,
    snoozed: HashMap<String, i64>,
    shown_update: Option<String>,
}

impl Stored {
    fn decode(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        Self {
            dismissed: value["dismissed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect(),
            snoozed: value["snoozed"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(id, until)| Some((id.clone(), until.as_i64()?)))
                .collect(),
            shown_update: value["shown_update"].as_str().map(str::to_owned),
        }
    }

    fn encode(&self) -> String {
        json!({
            "dismissed": self.dismissed,
            "snoozed": self.snoozed,
            "shown_update": self.shown_update,
        })
        .to_string()
    }

    fn mark_update_shown(&mut self, version: &str) -> bool {
        if self.update_hidden(version) {
            return false;
        }
        self.shown_update = Some(version.to_owned());
        true
    }

    fn update_hidden(&self, version: &str) -> bool {
        self.shown_update
            .as_deref()
            .is_some_and(|shown| !newer(version, shown))
    }
}

fn newer(version: &str, than: &str) -> bool {
    use desktop_runtime::updater::Version;
    match (Version::parse(version), Version::parse(than)) {
        (Ok(version), Ok(than)) => version > than,
        _ => version != than,
    }
}

impl Stored {
    fn merge_shipping(&mut self, dismissed: Vec<String>) {
        for id in dismissed {
            if !self.dismissed.contains(&id) {
                self.dismissed.push(id);
            }
        }
    }
}

async fn shipping_dismissals(
    runtime: &desktop_runtime::RuntimeHandle,
    store: Arc<anlg_desktop_identity::store_json::StoreJson>,
) -> Vec<String> {
    use crate::shipping_store::{DESKTOP, DISMISSED_TOASTS, read};
    let reply = runtime.service(move |_| read(store, DESKTOP, DISMISSED_TOASTS));
    let stored = match reply {
        Ok(reply) => reply.receive().await,
        Err(error) => Err(error),
    };
    match stored {
        Ok(value) => value
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "the shipping app's dismissed notices were not read");
            Vec::new()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Condition,
    Session,
    Day,
    Permanent,
    UntilNewer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    SignIn,
    Transcription,
    Intelligence,
    Recordings,
    Download,
    Install,
    AutomaticRestart,
    WhatsNew,
}

#[derive(Clone, Debug, PartialEq)]
struct Notice {
    id: String,
    dismissal: String,
    message: String,
    locale: &'static str,
    detail: Option<String>,
    action: Option<(crate::i18n::LocalizedText, Act)>,
    lifecycle: Lifecycle,
    error: bool,
    loading: bool,
    sticky: bool,
}

impl Notice {
    fn new(
        id: impl Into<String>,
        message: impl Into<String>,
        locale: &'static str,
        lifecycle: Lifecycle,
    ) -> Self {
        let id = id.into();
        Self {
            dismissal: id.clone(),
            id,
            message: message.into(),
            locale,
            detail: None,
            action: None,
            lifecycle,
            error: false,
            loading: false,
            sticky: false,
        }
    }

    fn presentation(&self) -> String {
        let (action_label, action_locale) = self
            .action
            .map(|(label, _)| (label.text, label.locale))
            .unwrap_or_default();
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{:?}:{:?}:{}",
            self.id,
            self.message,
            self.locale,
            self.detail.as_deref().unwrap_or_default(),
            self.error,
            self.loading,
            action_label,
            action_locale,
            self.action.map(|(_, act)| act),
            self.lifecycle,
            self.sticky,
        )
    }
}

struct Inputs<'a> {
    signed_in: Option<bool>,
    free: bool,
    stt: (&'a str, &'a str),
    llm: (&'a str, &'a str),
    section: Option<&'a str>,
    recordings_off: bool,
    live: bool,
    downloads: &'a [(String, u8)],
    update: &'a UpdateMenu,
    installing: bool,
    automatic: bool,
    restart: bool,
    updated: Option<&'a str>,
    locale: &'static str,
}

fn configured_stt(provider: &str, model: &str) -> bool {
    if provider.is_empty() || model.is_empty() {
        return false;
    }
    match provider {
        "anarlog" => {
            model == "cloud"
                || model.starts_with("soniqo-")
                || model == "apple-speech"
                || model.starts_with("am-")
                || model.starts_with("Quantized")
        }
        "soniqo" => model.starts_with("soniqo-"),
        "apple_speech" => model == "apple-speech",
        "local_file" => model == "local-file" || model.starts_with("whisper-"),
        _ => true,
    }
}

fn update_notice(
    update: &UpdateMenu,
    installing: bool,
    restart: bool,
    locale: &str,
) -> Option<Notice> {
    Some(match update {
        UpdateMenu::CheckForUpdate => return None,
        UpdateMenu::RestartToApply(version) => {
            let (message, msg_locale) = crate::i18n::tf_resolved_for(
                locale,
                "Anarlog {0} is ready to install",
                &[("0", version.as_ref())],
            );
            let act = if restart {
                Act::AutomaticRestart
            } else {
                Act::Install
            };
            Notice {
                action: (!installing)
                    .then_some((crate::i18n::t_resolved_for(locale, "Restart"), act)),
                sticky: true,
                ..Notice::new(
                    format!("desktop-update:{version}:ready"),
                    message,
                    msg_locale,
                    Lifecycle::Session,
                )
            }
        }
        UpdateMenu::Downloading(version, percent) => {
            let progress = percent
                .map(|percent| format!(" ({percent}%)"))
                .unwrap_or_default();
            let (message, msg_locale) = crate::i18n::tf_resolved_for(
                locale,
                "Downloading Anarlog {0}{progress}",
                &[("0", version.as_ref()), ("progress", &progress)],
            );
            Notice {
                loading: true,
                ..Notice::new(
                    format!("desktop-update:{version}:downloading"),
                    message,
                    msg_locale,
                    Lifecycle::Session,
                )
            }
        }
        UpdateMenu::Failed(version, message) => {
            let (text, msg_locale) = if message.is_empty() {
                let resolved = crate::i18n::t_resolved_for(locale, "The update download failed");
                (resolved.text.to_owned(), resolved.locale)
            } else {
                crate::i18n::message_resolved_for(locale, message)
            };
            Notice {
                action: (!installing)
                    .then_some((crate::i18n::t_resolved_for(locale, "Retry"), Act::Download)),
                error: true,
                ..Notice::new(
                    format!("desktop-update:{version}:failed"),
                    text,
                    msg_locale,
                    Lifecycle::Session,
                )
            }
        }
        UpdateMenu::Available(version) => {
            let (message, msg_locale) = crate::i18n::tf_resolved_for(
                locale,
                "Anarlog {0} is available",
                &[("0", version.as_ref())],
            );
            Notice {
                action: Some((
                    crate::i18n::t_resolved_for(locale, "Download"),
                    Act::Download,
                )),
                ..Notice::new(
                    format!("desktop-update:{version}:available"),
                    message,
                    msg_locale,
                    Lifecycle::Day,
                )
            }
        }
    })
}

fn registry(inputs: &Inputs) -> Vec<Notice> {
    let locale = inputs.locale;
    let loading = inputs.signed_in.is_none();
    let authed = inputs.signed_in == Some(true);
    let has_stt = configured_stt(inputs.stt.0, inputs.stt.1);
    let has_llm = !inputs.llm.0.is_empty() && !inputs.llm.1.is_empty();
    let pro_stt = matches!(inputs.stt, ("anarlog" | "hyprnote", "cloud"));
    let pro_llm = inputs.llm.0 == "anarlog";
    let usable_stt = has_stt && (!pro_stt || loading || (authed && !inputs.free));
    let usable_llm = has_llm && (loading || authed || !pro_llm);
    let signed_out = inputs.signed_in == Some(false);
    let mut notices = Vec::new();
    if !inputs.downloads.is_empty() {
        let single = inputs.downloads.len() == 1;
        let (message, msg_locale) = if single {
            crate::i18n::tf_resolved_for(
                locale,
                "Downloading {downloadingModel}",
                &[("downloadingModel", &inputs.downloads[0].0)],
            )
        } else {
            let count = inputs.downloads.len().to_string();
            crate::i18n::tf_resolved_for(locale, "Downloading {0} models", &[("0", &count)])
        };
        notices.push(Notice {
            detail: Some(
                inputs
                    .downloads
                    .iter()
                    .map(|(name, percent)| {
                        if single {
                            format!("{percent}%")
                        } else {
                            format!("{name}: {percent}%")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            loading: true,
            ..Notice::new("downloading-model", message, msg_locale, Lifecycle::Session)
        });
    }
    let update = update_notice(inputs.update, inputs.installing, inputs.restart, locale)
        .filter(|_| !inputs.live);
    notices.extend(match inputs.update {
        _ if !inputs.automatic => update,
        UpdateMenu::RestartToApply(version) => update.map(|notice| Notice {
            dismissal: version.to_string(),
            lifecycle: Lifecycle::UntilNewer,
            ..notice
        }),
        _ => None,
    });
    if let Some(version) = inputs.updated.filter(|_| !inputs.live) {
        let (message, msg_locale) =
            crate::i18n::tf_resolved_for(locale, "Updated to Anarlog {0}", &[("0", version)]);
        notices.push(Notice {
            action: Some((
                crate::i18n::t_resolved_for(locale, "What's new"),
                Act::WhatsNew,
            )),
            ..Notice::new(
                format!("updated:{version}"),
                message,
                msg_locale,
                Lifecycle::Session,
            )
        });
    }
    if signed_out {
        let message = crate::i18n::t_resolved_for(locale, "Sign in to get the most out of Anarlog");
        notices.push(Notice {
            dismissal: "auth-promotion".into(),
            action: Some((crate::i18n::t_resolved_for(locale, "Sign in"), Act::SignIn)),
            ..Notice::new(
                "sign-in-benefits",
                message.text,
                message.locale,
                Lifecycle::Permanent,
            )
        });
    }
    if inputs.recordings_off && inputs.section != Some("privacy") {
        let message = crate::i18n::t_resolved_for(locale, "Recording is unavailable");
        notices.push(Notice {
            detail: Some(crate::i18n::t_static(locale, crate::device_only::RECORDINGS_OFF).into()),
            action: Some((
                crate::i18n::t_resolved_for(locale, "Open Settings"),
                Act::Recordings,
            )),
            sticky: true,
            ..Notice::new(
                "recordings-off",
                message.text,
                message.locale,
                Lifecycle::Session,
            )
        });
    }
    if !usable_stt && inputs.section != Some("transcription") {
        let message = crate::i18n::t_resolved_for(locale, "Transcription provider needed");
        notices.push(Notice {
            action: Some((
                crate::i18n::t_resolved_for(locale, "Add"),
                Act::Transcription,
            )),
            ..Notice::new(
                "missing-stt",
                message.text,
                message.locale,
                Lifecycle::Condition,
            )
        });
    }
    if usable_stt && !usable_llm && inputs.section != Some("intelligence") {
        let message = crate::i18n::t_resolved_for(locale, "Language model needed");
        notices.push(Notice {
            action: Some((
                crate::i18n::t_resolved_for(locale, "Add"),
                Act::Intelligence,
            )),
            ..Notice::new(
                "missing-llm",
                message.text,
                message.locale,
                Lifecycle::Condition,
            )
        });
    }
    if signed_out && has_llm && has_stt && !pro_stt && !pro_llm {
        let message = crate::i18n::t_resolved_for(locale, "Pro features available");
        notices.push(Notice {
            dismissal: "auth-promotion".into(),
            action: Some((crate::i18n::t_resolved_for(locale, "Upgrade"), Act::SignIn)),
            ..Notice::new(
                "upgrade-to-pro",
                message.text,
                message.locale,
                Lifecycle::Permanent,
            )
        });
    }
    notices
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

impl Notifications {
    pub(super) fn restart_for_updates(&self) -> bool {
        self.preferences
            .as_ref()
            .and_then(|preferences| preferences.get("restart_for_updates"))
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(false)
    }

    pub(super) fn automatic_updates(&self) -> Option<bool> {
        let preferences = self.preferences.as_ref()?;
        Some(
            preferences
                .get("automatic_updates")
                .and_then(|setting| setting.value.as_bool())
                .unwrap_or(true),
        )
    }

    fn dismissed(&self, notice: &Notice, now: i64) -> bool {
        if self.session_dismissed.contains(&notice.dismissal) {
            return true;
        }
        let Some(stored) = &self.stored else {
            return notice.lifecycle != Lifecycle::Condition;
        };
        match notice.lifecycle {
            Lifecycle::Condition | Lifecycle::Session => false,
            Lifecycle::Permanent => stored.dismissed.contains(&notice.dismissal),
            Lifecycle::Day => stored.snoozed.get(&notice.dismissal) > Some(&now),
            Lifecycle::UntilNewer => stored.update_hidden(&notice.dismissal),
        }
    }

    fn timed_out(&mut self, dismissal: String) {
        self.session_dismissed.insert(dismissal);
    }

    fn current(&self, notices: Vec<Notice>, now: i64) -> Option<Notice> {
        notices
            .into_iter()
            .find(|notice| !self.dismissed(notice, now))
    }

    pub(super) fn floating_bar_enabled(&self) -> bool {
        self.preferences
            .as_ref()
            .and_then(|snapshot| snapshot.get("floating_bar_enabled"))
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(true)
    }
}

fn choice<'a>(snapshot: &'a Snapshot, key: &str) -> &'a str {
    snapshot
        .get(key)
        .and_then(|setting| setting.value.as_str())
        .unwrap_or_default()
}

impl ApplicationView {
    pub(super) fn watch_preferences(&mut self, cx: &mut Context<Self>) {
        if self.preferences_task.is_some() {
            return;
        }
        let reply = settings::watch(&self.runtime);
        let runtime = self.runtime.clone();
        let shipping = crate::shipping_store::ShippingStore::get(cx);
        self.preferences_task = Some(cx.spawn(async move |this, cx| {
            let stored =
                crate::product::local::data::setting_value(&runtime, DISMISSALS_KEY.into()).await;
            let mut stored = Stored::decode(stored.ok().flatten().as_ref());
            if let Some(store) = shipping {
                stored.merge_shipping(shipping_dismissals(&runtime, store).await);
            }
            let _ = this.update(cx, |this, _| this.notifications.stored = Some(stored));
            let result = async { reply?.receive().await }.await;
            let mut watch = match result {
                Ok(watch) => watch,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
                    return;
                }
            };
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            loop {
                if let Some(error) = watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok())
                {
                    let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
                    break;
                }
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let snapshot = cx
                    .background_executor()
                    .spawn(async move { settings::decode(&rows).map(Arc::new) })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        match snapshot {
                            Ok(snapshot) => {
                                let settings::Timeline {
                                    use_24_hour_time,
                                    timezone,
                                    show_folder,
                                    show_tags,
                                    upcoming_meetings_only,
                                    note_full_width,
                                } = settings::Timeline::new(&snapshot);
                                let week_start = crate::workspace::calendar::week_start(
                                    choice(&snapshot, "week_start"),
                                    crate::product::locale::system_time_locale().as_deref(),
                                );
                                this.device_approval.update(cx, |approval, _| {
                                    approval.set_clock(use_24_hour_time, timezone)
                                });
                                this.workspace.update(cx, |workspace, cx| {
                                    workspace.set_timeline_clock(use_24_hour_time, timezone, cx);
                                    workspace.set_timeline_metadata(
                                        show_folder,
                                        show_tags,
                                        upcoming_meetings_only,
                                        cx,
                                    );
                                    workspace.set_note_full_width(note_full_width, cx);
                                    workspace.set_calendar_week_start(week_start, cx);
                                    workspace.set_floating_bar_enabled(
                                        snapshot
                                            .get("floating_bar_enabled")
                                            .and_then(|setting| setting.value.as_bool())
                                            .unwrap_or(true),
                                        cx,
                                    );
                                });
                                crate::telemetry::apply_consent(&snapshot);
                                crate::telemetry::sync_settings_properties(&snapshot);
                                crate::product::catalog_remote::apply_settings(&snapshot);
                                this.automation.update(cx, |automation, _| {
                                    automation.set_preferences(snapshot.clone())
                                });
                                this.schedule_preferences(snapshot.clone(), cx);
                                let was_automatic = this.notifications.automatic_updates();
                                this.notifications.preferences = Some(snapshot);
                                this.sync_recording_reminder(cx);
                                match this.notifications.automatic_updates() {
                                    Some(false) => this.clear_pending_update(cx),
                                    Some(true) if was_automatic == Some(false) => {
                                        this.save_pending_update(cx)
                                    }
                                    _ => {}
                                }
                                this.sync_floating_bar(cx);
                            }
                            Err(error) => {
                                this.notifications.preferences = None;
                                this.cancel_recording_reminder(cx);
                                this.status_error(&error, cx);
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                if watch.snapshots.changed().await.is_err() {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        }));
    }

    pub(super) fn poll_downloads(&mut self, cx: &mut Context<Self>) {
        let downloads = self
            .native
            .as_ref()
            .map(|native| native.local.models.active_downloads())
            .unwrap_or_default();
        if downloads != self.notifications.downloads {
            self.notifications.downloads = downloads;
            cx.notify();
        }
    }

    fn notice(&mut self, cx: &mut Context<Self>) -> Option<Notice> {
        if self.closing || self.writers_paused {
            return None;
        }
        if super::startup::is_active(cx)
            || super::lock::is_gated(cx)
            || self.instruction.read(cx).is_active()
        {
            return None;
        }
        let snapshot = self.notifications.preferences.clone()?;
        let product = self.product.as_ref().map(|product| product.read(cx));
        if product.is_some_and(|product| matches!(product.route, ProductRoute::Onboarding)) {
            return None;
        }
        let section = product.map(|product| product.active_section());
        let cloud = self
            .native
            .as_ref()
            .is_some_and(|native| native.cloud.service.is_some());
        let account = cx
            .try_global::<crate::product::account::Account>()
            .filter(|_| cloud);
        let signed_in = account.map(|account| account.signed_in());
        let free = account.is_some_and(|account| {
            account.signed_in()
                && account.tier(crate::product::account::now())
                    == Some(crate::product::account::Tier::Free)
        });
        let downloads = self.notifications.downloads.clone();
        let update = self.update_menu();
        let failed = matches!(update, UpdateMenu::Failed(..));
        if self.notifications.update_failed && !failed {
            self.notifications
                .session_dismissed
                .retain(|id| !id.ends_with(":failed"));
        }
        self.notifications.update_failed = failed;
        if self.notifications.downloading && downloads.is_empty() {
            self.notifications
                .session_dismissed
                .remove("downloading-model");
        }
        self.notifications.downloading = !downloads.is_empty();
        let locale = crate::i18n::current_locale(cx);
        let restart = self.notifications.restart_for_updates()
            && self.main_window_active
            && !matches!(&update, UpdateMenu::RestartToApply(version) if self.notifications.restart_held.as_ref() == Some(version));
        let notices = if self.startup_error.is_some() {
            update_notice(&update, self.update_installing(), restart, locale)
                .into_iter()
                .collect()
        } else {
            registry(&Inputs {
                signed_in,
                free,
                stt: (
                    choice(&snapshot, "current_stt_provider"),
                    crate::product::provider_catalog::stt_model(
                        choice(&snapshot, "current_stt_provider"),
                        choice(&snapshot, "current_stt_model"),
                    ),
                ),
                llm: (
                    choice(&snapshot, "current_llm_provider"),
                    choice(&snapshot, "current_llm_model"),
                ),
                section,
                recordings_off: crate::device_only::recordings_off(&snapshot),
                live: self.meeting_live(),
                downloads: &downloads,
                update: &update,
                installing: self.update_installing(),
                automatic: self.notifications.automatic_updates() == Some(true),
                restart,
                updated: self.notifications.updated,
                locale,
            })
        };
        self.notifications.current(notices, now_ms())
    }

    pub(super) fn hold_automatic_restart(&mut self) {
        if let UpdateMenu::RestartToApply(version) = self.update_menu() {
            self.notifications.restart_held = Some(version);
        }
    }

    pub(super) fn sync_notice(&mut self, window: &Window, cx: &mut Context<Self>) {
        let mut notice = self.notice(cx);
        if let Some((shown, presentation)) = &self.notifications.shown
            && !toasts::is_showing(&shown.id, cx)
        {
            if matches!(shown.action, Some((_, Act::AutomaticRestart))) {
                if notice.as_ref().map(Notice::presentation).as_ref() == Some(presentation) {
                    self.notifications.shown = None;
                    self.hold_automatic_restart();
                    notice = self.notice(cx);
                }
            } else if shown.sticky {
                self.notifications.shown = None;
            }
        }
        let presentation = notice.as_ref().map(Notice::presentation);
        if self.notifications.shown.as_ref().map(|(_, shown)| shown) == presentation.as_ref() {
            return;
        }
        let previous = self.notifications.shown.take();
        self.notifications.shown = notice.clone().zip(presentation);
        cx.defer_in(window, move |this, _, cx| {
            if let Some((previous, _)) = previous
                && notice
                    .as_ref()
                    .is_none_or(|notice| notice.id != previous.id)
            {
                toasts::dismiss(&previous.id, cx);
            }
            if let Some(notice) = notice {
                toasts::show(this.notice_toast(notice, cx), cx);
            }
        });
    }

    pub(super) fn audio_stopped(&mut self, stopped_at_ms: u64, cx: &mut Context<Self>) {
        let seconds = stopped_at_ms / 1000;
        let at = if seconds >= 3600 {
            format!(
                "{}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        } else {
            format!("{}:{:02}", seconds / 60, seconds % 60)
        };
        let (title, locale) =
            crate::i18n::tf_resolved("Audio stopped {0} into the recording", &[("0", &at)], cx);
        toasts::show(
            toasts::Toast::warning(title)
                .locale(locale)
                .description(crate::i18n::t(
                    "The rest of the meeting wasn't recorded. The note keeps what was captured.",
                    cx,
                ))
                .sticky(),
            cx,
        );
    }

    fn notice_toast(&self, notice: Notice, cx: &mut Context<Self>) -> toasts::Toast {
        let view = cx.entity().downgrade();
        let mut toast = if notice.loading {
            toasts::Toast::loading(notice.message.clone())
        } else if notice.error {
            toasts::Toast::error(notice.message.clone())
        } else {
            toasts::Toast::info(notice.message.clone())
        }
        .id(SharedString::from(notice.id.clone()))
        .locale(notice.locale)
        .dismissible(notice.lifecycle != Lifecycle::Condition);
        if notice.sticky {
            toast = toast
                .sticky()
                .dismiss_label(crate::i18n::t_resolved("Later", cx));
        }
        if let Some(detail) = notice.detail.clone() {
            toast = toast.description(detail);
        }
        if let Some((label, act)) = notice.action {
            if act == Act::WhatsNew {
                toast = toast.keep_on_action();
            }
            let view = view.clone();
            let locale = crate::i18n::current_locale(cx);
            let restarting = move |seconds: u64| {
                crate::i18n::tf_resolved_for(
                    locale,
                    "Restarting in {0}s",
                    &[("0", &seconds.to_string())],
                )
            };
            toast = if act == Act::AutomaticRestart {
                let version = match self.update_menu() {
                    UpdateMenu::RestartToApply(version) => Some(version),
                    _ => None,
                };
                toast.automatic_countdown(AUTOMATIC_RESTART_COUNTDOWN, restarting, move |_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.restart_for_ready_update(version.as_deref(), cx)
                    });
                })
            } else if act == Act::Install {
                toast.countdown_action(label, RESTART_COUNTDOWN, restarting, move |cx| {
                    let _ = view.update(cx, |this, cx| this.apply_update(false, cx));
                })
            } else {
                toast.localized_action(label, move |window, cx| {
                    let _ = view.update(cx, |this, cx| this.notice_action(act, window, cx));
                })
            };
        }
        let dismissal = notice.dismissal.clone();
        let timed_out = view.clone();
        toast
            .on_dismiss(move |_, cx| {
                let _ = view.update(cx, |this, cx| this.dismiss_notice(&notice, cx));
            })
            .on_timeout(move |cx| {
                let _ = timed_out.update(cx, |this, cx| {
                    this.notifications.timed_out(dismissal.clone());
                    cx.notify();
                });
            })
    }

    pub(super) fn capture_failed(&mut self, error: &ServiceError, cx: &mut Context<Self>) {
        if matches!(error, ServiceError::Cancelled) {
            return;
        }
        if matches!(error, ServiceError::Failed(reason) if reason.as_ref() == ALREADY_RECORDING) {
            let reason = crate::i18n::t_resolved(ALREADY_RECORDING, cx);
            let toast = toasts::Toast::error(reason.text).locale(reason.locale);
            return toasts::show(toast.id(ALREADY_RECORDING), cx);
        }
        let Some(setup) = Setup::of(error) else {
            return self.status_error(error, cx);
        };
        let message = crate::i18n::t_resolved(setup.message(), cx);
        let toast = toasts::Toast::error(message.text).locale(message.locale);
        self.setup_toast(toast, setup, cx);
    }

    pub(super) fn recording_without_transcript(&mut self, setup: Setup, cx: &mut Context<Self>) {
        let title = crate::i18n::t_resolved("Recording without a transcript", cx);
        let toast = toasts::Toast::warning(title.text)
            .locale(title.locale)
            .description(setup.saved_audio_message(cx));
        if setup == Setup::SignIn {
            self.setup_toast(toast, setup, cx);
        } else {
            toasts::show(toast.id(CAPTURE_SETUP_TOAST), cx);
        }
    }

    pub(super) fn recording_without_transcript_failed(&mut self, cx: &mut Context<Self>) {
        toasts::dismiss(CAPTURE_SETUP_TOAST, cx);
    }

    pub(super) fn recorded_without_transcript(&mut self, setup: Setup, cx: &mut Context<Self>) {
        let title = crate::i18n::t_resolved("Recording saved without a transcript", cx);
        let toast = toasts::Toast::warning(title.text)
            .locale(title.locale)
            .description(crate::i18n::t(setup.message(), cx));
        self.setup_toast(toast, setup, cx);
    }

    fn setup_toast(&mut self, toast: toasts::Toast, setup: Setup, cx: &mut Context<Self>) {
        let (label, act) = match setup {
            Setup::SignIn => ("Sign in", Act::SignIn),
            Setup::DeviceRecordings => ("Open Settings", Act::Recordings),
            _ => ("Open Settings", Act::Transcription),
        };
        let view = cx.entity().downgrade();
        toasts::show(
            toast.id(CAPTURE_SETUP_TOAST).localized_action(
                crate::i18n::t_resolved(label, cx),
                move |window, cx| {
                    let _ = view.update(cx, |this, cx| this.notice_action(act, window, cx));
                },
            ),
            cx,
        );
    }

    fn notice_action(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::SignIn => {
                if let Some(cloud) = self
                    .native
                    .as_ref()
                    .and_then(|native| native.cloud.service.clone())
                {
                    cx.spawn(async move |this, cx| {
                        if let Err(error) = cloud.sign_in().await {
                            let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
                        }
                    })
                    .detach();
                }
            }
            Act::Transcription => self.open_product(ProductRoute::Transcription, window, cx),
            Act::Recordings => self.open_product(ProductRoute::Permissions, window, cx),
            Act::Intelligence => self.open_product(ProductRoute::Intelligence, window, cx),
            Act::Download => self.download_update(false, cx),
            Act::Install | Act::AutomaticRestart => self.apply_update(false, cx),
            Act::WhatsNew => super::release_notes::open_whats_new(self, cx),
        }
    }

    fn dismiss_notice(&mut self, notice: &Notice, cx: &mut Context<Self>) {
        if notice.lifecycle == Lifecycle::UntilNewer {
            return self.update_toast_shown(&notice.dismissal, cx);
        }
        let stored = self.notifications.stored.get_or_insert_default();
        match notice.lifecycle {
            Lifecycle::Condition | Lifecycle::UntilNewer => return,
            Lifecycle::Session => {
                self.notifications
                    .session_dismissed
                    .insert(notice.dismissal.clone());
                return;
            }
            Lifecycle::Permanent if !stored.dismissed.contains(&notice.dismissal) => {
                stored.dismissed.push(notice.dismissal.clone())
            }
            Lifecycle::Permanent => return,
            Lifecycle::Day => {
                stored
                    .snoozed
                    .insert(notice.dismissal.clone(), now_ms() + DAY_MS);
            }
        }
        self.save_dismissals(notice.lifecycle == Lifecycle::Permanent, cx);
    }

    fn update_toast_shown(&mut self, version: &str, cx: &mut Context<Self>) {
        let stored = self.notifications.stored.get_or_insert_default();
        if stored.mark_update_shown(version) {
            self.save_dismissals(false, cx);
        }
    }

    fn save_dismissals(&mut self, permanent: bool, cx: &mut Context<Self>) {
        let stored = self.notifications.stored.get_or_insert_default();
        let value = stored.encode();
        let shipping = permanent
            .then(|| crate::shipping_store::ShippingStore::get(cx))
            .flatten()
            .map(|store| (store, json!(stored.dismissed)));
        let reply = self.runtime.submit(move |services| async move {
            if let Some((store, dismissed)) = shipping {
                use crate::shipping_store::{DESKTOP, DISMISSED_TOASTS, write};
                write(store, DESKTOP, DISMISSED_TOASTS, dismissed).await?;
            }
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
                    vec![json!(DISMISSALS_KEY), json!(value)],
                )
                .await
                .map(|_| ())
                .map_err(|error| desktop_runtime::ServiceError::Failed(error.to_string().into()))
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = async { reply?.receive().await }.await {
                let _ = this.update(cx, |this, cx| this.status_error(&error, cx));
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn channel_runs_honor_notices_dismissed_in_the_shipping_app() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let store = Arc::new(anlg_desktop_identity::store_json::StoreJson::at(
            root.path().join("store.json"),
        ));
        store
            .set("desktop", "DismissedToasts", json!(["auth-promotion"]))
            .unwrap();
        let mut stored = Stored::decode(Some(&json!({"dismissed": ["x"]})));

        stored.merge_shipping(shipping_dismissals(&runtime, store).await);

        assert_eq!(stored.dismissed, ["x", "auth-promotion"]);
        runtime.shutdown().await.unwrap();
    }

    fn inputs<'a>(stt: (&'a str, &'a str), llm: (&'a str, &'a str)) -> Inputs<'a> {
        Inputs {
            signed_in: None,
            free: false,
            stt,
            llm,
            section: None,
            recordings_off: false,
            live: false,
            downloads: &[],
            update: &UpdateMenu::CheckForUpdate,
            installing: false,
            automatic: false,
            restart: false,
            updated: None,
            locale: crate::i18n::SOURCE_LOCALE,
        }
    }

    fn ids(notices: &[Notice]) -> Vec<&str> {
        notices.iter().map(|notice| notice.id.as_str()).collect()
    }

    #[test]
    fn registry_orders_notices_and_honors_auth_tabs_meetings_and_dismissals() {
        let missing = ("", "");
        let local = ("anarlog", "soniqo-parakeet-streaming");
        let cloud = ("anarlog", "cloud");
        let byok = ("openai", "gpt-4o");
        assert_eq!(ids(&registry(&inputs(missing, missing))), ["missing-stt"]);
        assert!(
            registry(&Inputs {
                section: Some("transcription"),
                ..inputs(missing, missing)
            })
            .is_empty()
        );
        assert!(
            registry(&Inputs {
                section: Some("intelligence"),
                ..inputs(local, missing)
            })
            .is_empty()
        );
        assert_eq!(ids(&registry(&inputs(local, missing))), ["missing-llm"]);
        assert!(registry(&inputs(cloud, ("anarlog", "auto"))).is_empty());
        let recordings_off = Inputs {
            recordings_off: true,
            ..inputs(("local_file", "whisper-small"), ("local", "a.gguf"))
        };
        assert_eq!(ids(&registry(&recordings_off)), ["recordings-off"]);
        assert!(
            registry(&Inputs {
                section: Some("privacy"),
                ..recordings_off
            })
            .is_empty()
        );
        let signed_out = Inputs {
            signed_in: Some(false),
            ..inputs(cloud, byok)
        };
        assert_eq!(
            ids(&registry(&signed_out)),
            ["sign-in-benefits", "missing-stt"]
        );
        assert_eq!(
            ids(&registry(&Inputs {
                signed_in: Some(false),
                ..inputs(("hyprnote", "cloud"), byok)
            })),
            ["sign-in-benefits", "missing-stt"]
        );
        let free = Inputs {
            signed_in: Some(true),
            free: true,
            ..inputs(cloud, byok)
        };
        assert_eq!(ids(&registry(&free)), ["missing-stt"]);
        let update = UpdateMenu::Available("1.2.0".into());
        let downloads = [("Parakeet".to_owned(), 40)];
        let busy = Inputs {
            signed_in: Some(false),
            downloads: &downloads,
            update: &update,
            ..inputs(local, byok)
        };
        assert_eq!(
            ids(&registry(&busy)),
            [
                "downloading-model",
                "desktop-update:1.2.0:available",
                "sign-in-benefits",
                "upgrade-to-pro"
            ]
        );
        assert_eq!(registry(&busy)[0].message, "Downloading Parakeet");
        let live = Inputs {
            live: true,
            downloads: &[],
            ..busy
        };
        assert_eq!(
            ids(&registry(&live)),
            ["sign-in-benefits", "upgrade-to-pro"]
        );

        let mut notifications = Notifications::default();
        let now = now_ms();
        let notices = registry(&Inputs {
            update: &update,
            ..signed_out
        });
        assert_eq!(
            notifications
                .current(notices.clone(), now)
                .map(|notice| notice.id),
            Some("missing-stt".into()),
            "persistent notices wait for stored dismissals"
        );
        notifications.stored = Some(Stored {
            dismissed: vec!["auth-promotion".into()],
            snoozed: HashMap::from([("desktop-update:1.2.0:available".into(), now + DAY_MS)]),
            ..Stored::default()
        });
        assert_eq!(
            notifications
                .current(notices.clone(), now)
                .map(|notice| notice.id),
            Some("missing-stt".into())
        );
        notifications.stored = Some(Stored::default());
        assert_eq!(
            notifications
                .current(notices.clone(), now)
                .map(|notice| notice.id),
            Some("desktop-update:1.2.0:available".into())
        );
        for next in [Some("sign-in-benefits"), Some("missing-stt"), None] {
            let shown = notifications.current(notices.clone(), now).unwrap();
            notifications.timed_out(shown.dismissal);
            assert_eq!(
                notifications
                    .current(notices.clone(), now)
                    .map(|notice| notice.id),
                next.map(String::from)
            );
        }
        assert_eq!(
            Stored::decode(Some(
                &json!({"dismissed": ["auth-promotion"], "snoozed": {"a": 5}})
            )),
            Stored {
                dismissed: vec!["auth-promotion".into()],
                snoozed: HashMap::from([("a".into(), 5)]),
                ..Stored::default()
            }
        );
    }

    #[test]
    fn automatic_updates_show_only_a_downloaded_update_and_an_update_offers_whats_new() {
        let local = ("anarlog", "soniqo-parakeet-streaming");
        let byok = ("openai", "gpt-4o");
        for update in [
            UpdateMenu::Available("1.2.0".into()),
            UpdateMenu::Downloading("1.2.0".into(), Some(40)),
            UpdateMenu::Failed("1.2.0".into(), "offline".into()),
        ] {
            let manual = Inputs {
                update: &update,
                ..inputs(local, byok)
            };
            assert_eq!(registry(&manual).len(), 1, "{update:?}");
            let automatic = Inputs {
                automatic: true,
                ..manual
            };
            assert!(registry(&automatic).is_empty(), "{update:?}");
        }

        let updated = Inputs {
            automatic: true,
            updated: Some("1.2.0"),
            ..inputs(local, byok)
        };
        let notices = registry(&updated);
        assert_eq!(ids(&notices), ["updated:1.2.0"]);
        assert_eq!(notices[0].message, "Updated to Anarlog 1.2.0");
        assert_eq!(
            notices[0].action,
            Some((
                crate::i18n::LocalizedText::english("What's new"),
                Act::WhatsNew
            ))
        );
        assert_eq!(notices[0].lifecycle, Lifecycle::Session);
        assert!(
            registry(&Inputs {
                live: true,
                ..updated
            })
            .is_empty()
        );
    }

    #[test]
    fn update_toast_follows_the_lifecycle_update_state() {
        let notice = |update: UpdateMenu, installing| {
            update_notice(&update, installing, false, crate::i18n::SOURCE_LOCALE)
        };
        assert_eq!(notice(UpdateMenu::CheckForUpdate, false), None);
        let downloading = notice(UpdateMenu::Downloading("1.2.0".into(), Some(58)), false).unwrap();
        assert_eq!(downloading.message, "Downloading Anarlog 1.2.0 (58%)");
        assert!(downloading.loading && downloading.action.is_none());
        let ready = notice(UpdateMenu::RestartToApply("1.2.0".into()), false).unwrap();
        assert_eq!(
            ready.action,
            Some((crate::i18n::LocalizedText::english("Restart"), Act::Install))
        );
        let installing = notice(UpdateMenu::RestartToApply("1.2.0".into()), true).unwrap();
        assert_eq!(installing.action, None);
        let failed = notice(UpdateMenu::Failed("1.2.0".into(), "".into()), false).unwrap();
        assert_eq!(
            (failed.message.as_str(), failed.action, failed.error),
            (
                "The update download failed",
                Some((crate::i18n::LocalizedText::english("Retry"), Act::Download)),
                true
            )
        );
    }

    fn ready(version: &str) -> UpdateMenu {
        UpdateMenu::RestartToApply(version.into())
    }

    fn automatic(update: &UpdateMenu) -> Inputs<'_> {
        Inputs {
            automatic: true,
            update,
            ..inputs(
                ("anarlog", "soniqo-parakeet-streaming"),
                ("openai", "gpt-4o"),
            )
        }
    }

    #[test]
    fn automatic_updates_show_one_ready_toast_naming_the_latest_download() {
        let older = ready("1.2.0");
        let notices = registry(&automatic(&older));
        assert_eq!(ids(&notices), ["desktop-update:1.2.0:ready"]);
        assert_eq!(notices[0].message, "Anarlog 1.2.0 is ready to install");
        assert_eq!(
            notices[0].action,
            Some((crate::i18n::LocalizedText::english("Restart"), Act::Install))
        );
        assert_eq!(notices[0].lifecycle, Lifecycle::UntilNewer);

        let busy = Inputs {
            signed_in: Some(false),
            updated: Some("1.1.0"),
            ..automatic(&older)
        };
        let notices = registry(&busy);
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.id.starts_with("desktop-update:"))
                .count(),
            1
        );
        let mut notifications = Notifications {
            stored: Some(Stored::default()),
            ..Notifications::default()
        };
        let now = now_ms();
        assert_eq!(
            notifications.current(notices, now).map(|notice| notice.id),
            Some("desktop-update:1.2.0:ready".into())
        );

        let newer = ready("1.3.0");
        assert_eq!(
            ids(&registry(&automatic(&newer))),
            ["desktop-update:1.3.0:ready"]
        );
        let mut stored = Stored::default();
        assert!(stored.mark_update_shown("1.2.0"));
        notifications.stored = Some(stored);
        let current = |notifications: &Notifications, update| {
            notifications
                .current(registry(&automatic(update)), now)
                .map(|notice| notice.id)
        };
        assert_eq!(current(&notifications, &older), None);
        assert_eq!(
            current(&notifications, &newer),
            Some("desktop-update:1.3.0:ready".into())
        );
    }

    #[test]
    fn a_shown_ready_toast_stays_hidden_for_its_version_after_a_relaunch() {
        let mut stored = Stored {
            dismissed: vec!["auth-promotion".into()],
            ..Stored::default()
        };
        assert!(stored.mark_update_shown("1.2.0"), "Later or its timeout");
        assert!(!stored.mark_update_shown("1.2.0"));
        assert!(!stored.mark_update_shown("1.1.0"));

        let saved: Value = serde_json::from_str(&stored.encode()).unwrap();
        let relaunched = Notifications {
            stored: Some(Stored::decode(Some(&saved))),
            ..Notifications::default()
        };
        assert_eq!(relaunched.stored.as_ref(), Some(&stored));
        let now = now_ms();
        let current = |update: &UpdateMenu| {
            relaunched
                .current(registry(&automatic(update)), now)
                .map(|notice| notice.id)
        };
        assert_eq!(current(&ready("1.2.0")), None);
        assert_eq!(
            current(&ready("1.1.0")),
            None,
            "an older version never brings it back"
        );
        assert_eq!(
            current(&ready("1.3.0")),
            Some("desktop-update:1.3.0:ready".into())
        );
        assert_eq!(
            current(&ready("1.3.0-rc.1")),
            Some("desktop-update:1.3.0-rc.1:ready".into())
        );
    }

    #[test]
    fn a_ready_update_stays_until_dismissed_and_counts_down_only_when_opted_in() {
        for automatic in [false, true] {
            let update = ready("1.2.0");
            let manual = Inputs {
                automatic,
                update: &update,
                ..inputs(
                    ("anarlog", "soniqo-parakeet-streaming"),
                    ("openai", "gpt-4o"),
                )
            };
            let notices = registry(&manual);
            assert_eq!(ids(&notices), ["desktop-update:1.2.0:ready"]);
            assert!(notices[0].sticky, "automatic: {automatic}");
            assert_eq!(notices[0].action.map(|(_, act)| act), Some(Act::Install));

            let opted_in = Inputs {
                restart: true,
                ..manual
            };
            let notices = registry(&opted_in);
            assert!(notices[0].sticky);
            assert_eq!(
                notices[0].action.map(|(_, act)| act),
                Some(Act::AutomaticRestart)
            );
            assert!(
                registry(&Inputs {
                    live: true,
                    ..opted_in
                })
                .is_empty()
            );
            assert_eq!(
                registry(&Inputs {
                    installing: true,
                    ..opted_in
                })[0]
                    .action,
                None
            );
        }
    }

    #[test]
    fn the_ready_toast_waits_for_a_live_meeting_to_end() {
        let update = ready("1.2.0");
        let during = Inputs {
            live: true,
            ..automatic(&update)
        };
        assert!(registry(&during).is_empty());
        assert_eq!(
            ids(&registry(&Inputs {
                live: false,
                ..during
            })),
            ["desktop-update:1.2.0:ready"]
        );
    }
}
