use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STARTED_NOTIFICATION_LINGER: Duration = Duration::from_secs(5 * 60);

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn started_notification_remaining(start_time: i64, now_unix: i64) -> Duration {
    let deadline = start_time.saturating_add(STARTED_NOTIFICATION_LINGER.as_secs() as i64);
    Duration::from_secs(deadline.saturating_sub(now_unix).max(0) as u64)
}

pub fn should_dismiss_started_notification(start_time: i64, now_unix: i64) -> bool {
    started_notification_remaining(start_time, now_unix).is_zero()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ParticipantStatus {
    #[default]
    Accepted,
    Maybe,
    Declined,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Participant {
    pub name: Option<String>,
    pub email: String,
    pub status: ParticipantStatus,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventDetails {
    pub what: String,
    pub timezone: Option<String>,
    pub location: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationFooter {
    pub text: String,
    pub action_label: String,
    pub icon: Option<NotificationIcon>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub enum NotificationSource {
    #[serde(rename = "calendar_event")]
    CalendarEvent { event_id: String },
    #[serde(rename = "session")]
    Session { session_id: String },
    #[serde(rename = "mic_detected")]
    MicDetected {
        app_names: Vec<String>,
        #[serde(default)]
        app_ids: Vec<String>,
        #[serde(default)]
        event_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub enum NotificationIconAsset {
    #[serde(rename = "app_icon")]
    AppIcon,
    #[serde(rename = "calendar")]
    Calendar,
    #[serde(rename = "system_symbol")]
    SystemSymbol { name: String },
    #[serde(rename = "bundle_id")]
    BundleId { bundle_id: String },
    #[serde(rename = "path")]
    Path { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub enum NotificationIcon {
    #[serde(rename = "hidden")]
    Hidden,
    #[serde(rename = "bundle_id")]
    BundleId { bundle_id: String },
    #[serde(rename = "system_symbol")]
    SystemSymbol { name: String },
    #[serde(rename = "path")]
    Path { path: String },
    #[serde(rename = "overlay")]
    Overlay {
        base: NotificationIconAsset,
        badge: NotificationIconAsset,
    },
}

#[derive(Debug, Clone)]
pub struct NotificationContext {
    pub key: String,
    pub source: Option<NotificationSource>,
    pub action: Option<NotificationAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotificationActionVariant {
    Default,
    Destructive,
}

/// An explicit calendar reminder action. These are intentionally semantic so the
/// app can decide whether foregrounding its window is appropriate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationAction {
    JoinAndRecord,
    OpenMeeting,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationActionMenu {
    pub label: String,
    pub action: NotificationAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationCountdown {
    StopListening,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationLabels {
    pub open_anarlog: String,
    pub accept: String,
    pub options: String,
    pub create_new_note: String,
    pub show_less: String,
    pub close: String,
    pub what: String,
    pub time_zone: String,
    pub who: String,
    pub location: String,
    pub started: String,
    pub starting_soon: String,
    pub starting_in_minutes: Vec<String>,
    pub begins_in: String,
    pub stop_listening_in_seconds: Vec<String>,
}

impl NotificationLabels {
    pub fn english() -> Self {
        Self {
            open_anarlog: "Open Anarlog".into(),
            accept: "Accept".into(),
            options: "Options".into(),
            create_new_note: "Create New Note...".into(),
            show_less: "Show less".into(),
            close: "Close".into(),
            what: "What:".into(),
            time_zone: "Invitee Time Zone:".into(),
            who: "Who:".into(),
            location: "Where:".into(),
            started: "Started".into(),
            starting_soon: "Starting soon".into(),
            starting_in_minutes: (1..=5)
                .map(|minutes| match minutes {
                    1 => "Starting in 1 minute".into(),
                    _ => format!("Starting in {minutes} minutes"),
                })
                .collect(),
            begins_in: "Begins in {time}".into(),
            stop_listening_in_seconds: (0..=30)
                .map(|seconds| format!("Anarlog will stop listening in {seconds} seconds."))
                .collect(),
        }
    }

    pub fn compact_schedule(&self, remaining: Option<Duration>) -> &str {
        let Some(remaining) = remaining else {
            return &self.starting_soon;
        };
        if remaining.is_zero() {
            return &self.started;
        }
        self.starting_in_minutes
            .get(whole_minutes(remaining) as usize - 1)
            .unwrap_or(&self.starting_soon)
    }

    pub fn expanded_schedule(&self, remaining: Duration) -> String {
        if remaining.is_zero() {
            return self.started.clone();
        }
        let seconds = remaining.as_secs();
        self.begins_in
            .replace("{time}", &format!("{}:{:02}", seconds / 60, seconds % 60))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Notification {
    pub key: Option<String>,
    pub title: String,
    pub message: String,
    pub timeout: Option<std::time::Duration>,
    pub source: Option<NotificationSource>,
    pub start_time: Option<i64>,
    pub participants: Option<Vec<Participant>>,
    pub event_details: Option<EventDetails>,
    pub action_label: Option<String>,
    pub action_variant: Option<NotificationActionVariant>,
    pub action: Option<NotificationAction>,
    pub action_menu: Option<NotificationActionMenu>,
    pub countdown: Option<NotificationCountdown>,
    pub options: Option<Vec<String>>,
    pub footer: Option<NotificationFooter>,
    pub icon: Option<NotificationIcon>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryAction<'a> {
    Accept { label: &'a str, destructive: bool },
    Options(&'a [String]),
}

#[derive(Debug, Clone)]
pub struct DismissTimer {
    total: Duration,
    remaining: Duration,
    running_since: Option<Instant>,
}

impl DismissTimer {
    pub fn new(total: Duration) -> Self {
        Self::at(total, Instant::now())
    }

    pub fn at(total: Duration, now: Instant) -> Self {
        Self {
            total,
            remaining: total,
            running_since: Some(now),
        }
    }

    pub fn total(&self) -> Duration {
        self.total
    }

    pub fn is_running(&self) -> bool {
        self.running_since.is_some()
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        match self.running_since {
            Some(started) => self
                .remaining
                .saturating_sub(now.saturating_duration_since(started)),
            None => self.remaining,
        }
    }

    pub fn progress_ratio(&self, now: Instant) -> f64 {
        if self.total.is_zero() {
            return 0.0;
        }

        self.remaining(now).as_secs_f64() / self.total.as_secs_f64()
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        self.remaining(now).is_zero()
    }

    pub fn pause(&mut self, now: Instant) {
        if let Some(started) = self.running_since.take() {
            self.remaining = self
                .remaining
                .saturating_sub(now.saturating_duration_since(started));
        }
    }

    pub fn resume(&mut self, now: Instant) {
        if self.running_since.is_none() {
            self.running_since = Some(now);
        }
    }
}

impl Notification {
    pub fn builder() -> NotificationBuilder {
        NotificationBuilder::default()
    }

    pub fn is_persistent(&self) -> bool {
        self.timeout.is_none()
    }

    pub fn is_destructive_action(&self) -> bool {
        matches!(
            self.action_variant,
            Some(NotificationActionVariant::Destructive)
        )
    }

    pub fn shows_stop_countdown(&self) -> bool {
        self.countdown == Some(NotificationCountdown::StopListening)
            && self.timeout.is_some_and(|timeout| !timeout.is_zero())
    }

    pub fn has_options(&self) -> bool {
        self.options
            .as_deref()
            .is_some_and(|options| !options.is_empty())
    }

    pub fn has_action_menu(&self) -> bool {
        self.action_menu.is_some()
    }

    pub fn has_expandable_content(&self) -> bool {
        if matches!(self.source, Some(NotificationSource::CalendarEvent { .. })) {
            return false;
        }

        self.participants
            .as_ref()
            .is_some_and(|participants| !participants.is_empty())
            || self.event_details.is_some()
    }

    pub fn expanded_action_label<'a>(&'a self, labels: &'a NotificationLabels) -> &'a str {
        self.action_label.as_deref().unwrap_or(&labels.accept)
    }

    pub fn primary_action<'a>(&'a self, labels: &'a NotificationLabels) -> PrimaryAction<'a> {
        if let Some(options) = self
            .options
            .as_deref()
            .filter(|options| !options.is_empty())
        {
            return PrimaryAction::Options(options);
        }

        PrimaryAction::Accept {
            label: self.action_label.as_deref().unwrap_or(&labels.open_anarlog),
            destructive: self.is_destructive_action(),
        }
    }

    pub fn compact_title(&self) -> &str {
        self.title.as_str()
    }

    pub fn expanded_title(&self) -> &str {
        self.event_details
            .as_ref()
            .map(|details| details.what.as_str())
            .filter(|title| !title.is_empty())
            .unwrap_or(self.title.as_str())
    }

    pub fn should_dismiss_started(&self, now_unix: i64) -> bool {
        self.start_time
            .is_some_and(|start_time| should_dismiss_started_notification(start_time, now_unix))
    }

    pub fn compact_message<'a>(
        &'a self,
        remaining: Option<Duration>,
        labels: &'a NotificationLabels,
    ) -> &'a str {
        if self.start_time.is_some() {
            return labels.compact_schedule(remaining);
        }

        if self.shows_stop_countdown() {
            return labels
                .stop_listening_in_seconds
                .get(whole_seconds(remaining.unwrap_or_default()) as usize)
                .unwrap_or(&self.message);
        }

        &self.message
    }
}

pub fn whole_minutes(remaining: Duration) -> u64 {
    whole_seconds(remaining).div_ceil(60).max(1)
}

pub fn whole_seconds(remaining: Duration) -> u64 {
    remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
}

impl NotificationSource {
    pub fn default_icon(&self) -> Option<NotificationIcon> {
        match self {
            Self::CalendarEvent { .. } | Self::Session { .. } => None,
            Self::MicDetected { app_ids, .. } => app_ids
                .iter()
                .find_map(|app_id| NotificationIcon::from_app_id(app_id)),
        }
    }
}

impl NotificationIcon {
    pub fn from_app_id(app_id: &str) -> Option<Self> {
        if app_id.is_empty() || app_id.starts_with("pid:") {
            return None;
        }

        if is_filesystem_path(app_id) {
            return Some(Self::Path {
                path: app_id.to_string(),
            });
        }

        Some(Self::BundleId {
            bundle_id: app_id.to_string(),
        })
    }

    pub fn system_symbol(name: impl Into<String>) -> Self {
        Self::SystemSymbol { name: name.into() }
    }
}

fn is_filesystem_path(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("~/")
        || value.starts_with("~\\")
        || value.starts_with("\\\\")
        || is_windows_drive_path(value)
}

fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

#[derive(Default)]
pub struct NotificationBuilder {
    key: Option<String>,
    title: Option<String>,
    message: Option<String>,
    timeout: Option<std::time::Duration>,
    source: Option<NotificationSource>,
    start_time: Option<i64>,
    participants: Option<Vec<Participant>>,
    event_details: Option<EventDetails>,
    action_label: Option<String>,
    action_variant: Option<NotificationActionVariant>,
    action: Option<NotificationAction>,
    action_menu: Option<NotificationActionMenu>,
    countdown: Option<NotificationCountdown>,
    options: Option<Vec<String>>,
    footer: Option<NotificationFooter>,
    icon: Option<NotificationIcon>,
}

impl NotificationBuilder {
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn source(mut self, source: NotificationSource) -> Self {
        self.source = Some(source);
        self
    }

    pub fn start_time(mut self, start_time: i64) -> Self {
        self.start_time = Some(start_time);
        self
    }

    pub fn participants(mut self, participants: Vec<Participant>) -> Self {
        self.participants = Some(participants);
        self
    }

    pub fn event_details(mut self, event_details: EventDetails) -> Self {
        self.event_details = Some(event_details);
        self
    }

    pub fn action_label(mut self, action_label: impl Into<String>) -> Self {
        self.action_label = Some(action_label.into());
        self
    }

    pub fn action_variant(mut self, action_variant: NotificationActionVariant) -> Self {
        self.action_variant = Some(action_variant);
        self
    }

    pub fn action(mut self, action: NotificationAction) -> Self {
        self.action = Some(action);
        self
    }

    pub fn action_menu(mut self, label: impl Into<String>, action: NotificationAction) -> Self {
        self.action_menu = Some(NotificationActionMenu {
            label: label.into(),
            action,
        });
        self
    }

    pub fn countdown(mut self, countdown: NotificationCountdown) -> Self {
        self.countdown = Some(countdown);
        self
    }

    pub fn options(mut self, options: Vec<String>) -> Self {
        self.options = Some(options);
        self
    }

    pub fn footer(mut self, footer: NotificationFooter) -> Self {
        self.footer = Some(footer);
        self
    }

    pub fn icon(mut self, icon: NotificationIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn build(self) -> Notification {
        let source = self.source;
        let icon = self
            .icon
            .or_else(|| source.as_ref().and_then(NotificationSource::default_icon));

        Notification {
            key: self.key,
            title: self.title.unwrap(),
            message: self.message.unwrap(),
            timeout: self.timeout,
            source,
            start_time: self.start_time,
            participants: self.participants,
            event_details: self.event_details,
            action_label: self.action_label,
            action_variant: self.action_variant,
            action: self.action,
            action_menu: self.action_menu,
            countdown: self.countdown,
            options: self.options,
            footer: self.footer,
            icon,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_notifications_use_the_plain_app_icon() {
        let notification = Notification::builder()
            .key("evt-1")
            .title("Weekly sync")
            .message("Starting in 4 minutes")
            .source(NotificationSource::CalendarEvent {
                event_id: "evt-1".to_string(),
            })
            .build();

        assert_eq!(notification.icon, None);
    }

    #[test]
    fn mic_notifications_default_to_first_resolvable_app_icon() {
        let source = NotificationSource::MicDetected {
            app_names: vec!["Zoom".to_string()],
            app_ids: vec!["pid:42".to_string(), "us.zoom.xos".to_string()],
            event_ids: vec![],
        };

        assert_eq!(
            source.default_icon(),
            Some(NotificationIcon::BundleId {
                bundle_id: "us.zoom.xos".to_string(),
            })
        );
    }

    #[test]
    fn windows_and_unc_paths_are_path_icons() {
        assert_eq!(
            NotificationIcon::from_app_id(r"C:\Program Files\Zoom\Zoom.exe"),
            Some(NotificationIcon::Path {
                path: r"C:\Program Files\Zoom\Zoom.exe".to_string(),
            })
        );
        assert_eq!(
            NotificationIcon::from_app_id("D:/icons/zoom.png"),
            Some(NotificationIcon::Path {
                path: "D:/icons/zoom.png".to_string(),
            })
        );
        assert_eq!(
            NotificationIcon::from_app_id(r"\\server\share\app.exe"),
            Some(NotificationIcon::Path {
                path: r"\\server\share\app.exe".to_string(),
            })
        );
        assert_eq!(
            NotificationIcon::from_app_id(r"~\AppData\Local\Zoom.exe"),
            Some(NotificationIcon::Path {
                path: r"~\AppData\Local\Zoom.exe".to_string(),
            })
        );
        assert_eq!(
            NotificationIcon::from_app_id("us.zoom.xos"),
            Some(NotificationIcon::BundleId {
                bundle_id: "us.zoom.xos".to_string(),
            })
        );
    }

    #[test]
    fn notifications_use_explicit_icon_or_source_default() {
        let default_icon_notification = Notification::builder()
            .title("Title")
            .message("Message")
            .source(NotificationSource::MicDetected {
                app_names: vec!["Zoom".to_string()],
                app_ids: vec!["/Applications/Zoom.app".to_string()],
                event_ids: vec![],
            })
            .build();

        assert_eq!(
            default_icon_notification.icon,
            Some(NotificationIcon::Path {
                path: "/Applications/Zoom.app".to_string(),
            })
        );

        let explicit_icon_notification = Notification::builder()
            .title("Title")
            .message("Message")
            .source(NotificationSource::CalendarEvent {
                event_id: "evt-1".to_string(),
            })
            .icon(NotificationIcon::Hidden)
            .build();

        assert_eq!(
            explicit_icon_notification.icon,
            Some(NotificationIcon::Hidden)
        );
    }

    #[test]
    fn only_session_notifications_with_event_details_expand() {
        let calendar_notification = Notification::builder()
            .title("Standup")
            .message("Starting soon")
            .source(NotificationSource::CalendarEvent {
                event_id: "evt-1".to_string(),
            })
            .participants(vec![Participant {
                name: Some("Ada".to_string()),
                email: "ada@example.com".to_string(),
                status: ParticipantStatus::Accepted,
            }])
            .event_details(EventDetails {
                what: "Standup".to_string(),
                timezone: None,
                location: None,
            })
            .build();

        assert!(!calendar_notification.has_expandable_content());

        let session_notification = Notification::builder()
            .title("Design sync")
            .message("")
            .source(NotificationSource::Session {
                session_id: "sess-1".to_string(),
            })
            .event_details(EventDetails {
                what: "Design sync".to_string(),
                timezone: Some("America/Los_Angeles".to_string()),
                location: Some("Zoom".to_string()),
            })
            .build();

        assert!(session_notification.has_expandable_content());
        assert_eq!(session_notification.expanded_title(), "Design sync");
    }

    #[test]
    fn options_override_the_accept_action() {
        let notification = Notification::builder()
            .title("Choose a meeting")
            .message("")
            .action_label("Ignored")
            .options(vec!["Design sync".to_string(), "Planning".to_string()])
            .build();

        assert_eq!(
            notification.primary_action(&NotificationLabels::english()),
            PrimaryAction::Options(&["Design sync".to_string(), "Planning".to_string()])
        );
    }

    #[test]
    fn semantic_action_menu_keeps_the_primary_action() {
        let notification = Notification::builder()
            .title("Design sync")
            .message("Starting soon")
            .action_label("Join & record")
            .action(NotificationAction::JoinAndRecord)
            .action_menu("Open meeting", NotificationAction::OpenMeeting)
            .build();

        assert!(notification.has_action_menu());
        assert_eq!(
            notification.primary_action(&NotificationLabels::english()),
            PrimaryAction::Accept {
                label: "Join & record",
                destructive: false
            }
        );
    }

    #[test]
    fn countdowns_follow_the_supplied_labels_and_never_the_button_text() {
        let prompt = |label: &str| {
            Notification::builder()
                .title("회의가 끝났나요?")
                .message("곧 중지합니다.")
                .action_label(label)
                .action_variant(NotificationActionVariant::Destructive)
                .timeout(Duration::from_secs(30))
        };
        let labels = NotificationLabels {
            started: "시작됨".into(),
            starting_soon: "곧 시작".into(),
            starting_in_minutes: vec!["1분 후 시작".into(), "2분 후 시작".into()],
            begins_in: "{time} 후 시작".into(),
            stop_listening_in_seconds: (0..=30)
                .map(|seconds| format!("{seconds}초 후 중지"))
                .collect(),
            ..NotificationLabels::english()
        };

        let counting = prompt("중지")
            .countdown(NotificationCountdown::StopListening)
            .build();
        let at = |seconds| Some(Duration::from_secs_f64(seconds));
        assert_eq!(counting.compact_message(at(30.), &labels), "30초 후 중지");
        assert_eq!(counting.compact_message(at(4.2), &labels), "5초 후 중지");
        assert_eq!(counting.compact_message(at(0.), &labels), "0초 후 중지");
        assert_eq!(
            prompt("Stop").build().compact_message(at(4.2), &labels),
            "곧 중지합니다."
        );

        let reminder = Notification::builder()
            .title("Standup")
            .message("")
            .start_time(1_700_000_000)
            .build();
        for (seconds, compact, expanded) in [
            (90., "2분 후 시작", "1:30 후 시작"),
            (60., "1분 후 시작", "1:00 후 시작"),
            (5., "1분 후 시작", "0:05 후 시작"),
            (0., "시작됨", "시작됨"),
            (600., "곧 시작", "10:00 후 시작"),
        ] {
            let remaining = Duration::from_secs_f64(seconds);
            assert_eq!(reminder.compact_message(Some(remaining), &labels), compact);
            assert_eq!(labels.expanded_schedule(remaining), expanded);
        }
    }

    #[test]
    fn dismiss_timer_pauses_and_resumes_without_losing_progress() {
        let start = Instant::now();
        let mut timer = DismissTimer::at(Duration::from_secs(10), start);

        assert!((timer.progress_ratio(start) - 1.0).abs() < f64::EPSILON);

        let halfway = start + Duration::from_secs(4);
        timer.pause(halfway);
        assert!(!timer.is_running());
        assert_eq!(
            timer.remaining(halfway + Duration::from_secs(30)),
            Duration::from_secs(6)
        );

        let resumed = halfway + Duration::from_secs(8);
        timer.resume(resumed);
        assert_eq!(
            timer.remaining(resumed + Duration::from_secs(2)),
            Duration::from_secs(4)
        );
        assert!((timer.progress_ratio(resumed + Duration::from_secs(2)) - 0.4).abs() < 1e-9);
        assert!(timer.is_expired(resumed + Duration::from_secs(6)));

        let expired = resumed + Duration::from_secs(6);
        timer.pause(expired);
        timer.resume(expired);
        assert!(timer.is_running() && timer.is_expired(expired));
    }

    #[test]
    fn started_notifications_linger_five_minutes_after_start() {
        let start_time = 1_700_000_000;
        let notification = Notification::builder()
            .title("Standup")
            .message("Starting soon")
            .source(NotificationSource::CalendarEvent {
                event_id: "evt-1".to_string(),
            })
            .start_time(start_time)
            .build();

        assert!(!notification.should_dismiss_started(start_time + 4 * 60));
        assert!(notification.should_dismiss_started(start_time + 5 * 60));
        assert_eq!(
            started_notification_remaining(start_time, start_time + 2 * 60),
            Duration::from_secs(3 * 60)
        );
        assert!(
            !Notification::builder()
                .title("Mic")
                .message("")
                .build()
                .should_dismiss_started(start_time + 5 * 60)
        );
    }
}
