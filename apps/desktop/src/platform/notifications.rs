use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

pub use anlg_notification_interface::{Notification, NotificationContext, NotificationSource};
use anlg_notification_interface::{NotificationLabels, unix_now, whole_minutes, whole_seconds};
use desktop_runtime::{Result, ServiceError};

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Confirm,
    Accept,
    Dismiss,
    Timeout,
    Option(usize),
    Footer,
}

pub trait NotificationAdapter {
    fn show(&mut self, notification: &Notification) -> Result<()>;
}

pub struct NativeNotifications;

impl NotificationAdapter for NativeNotifications {
    fn show(&mut self, notification: &Notification) -> Result<()> {
        let labels = labels(notification, crate::i18n::active_locale(), unix_now());
        #[cfg(target_os = "linux")]
        {
            gtk::init().map_err(|error| ServiceError::Failed(error.to_string().into()))?;
            anlg_notification_linux::show(notification, &labels);
        }
        #[cfg(target_os = "macos")]
        anlg_notification_macos::show(notification, &labels);
        #[cfg(target_os = "windows")]
        anlg_notification_windows::show(notification, &labels);
        Ok(())
    }
}

fn labels(notification: &Notification, locale: &str, now_unix: i64) -> NotificationLabels {
    let minutes = notification.start_time.map_or(0, |start| {
        let seconds = start.saturating_sub(now_unix).max(0) as u64;
        whole_minutes(Duration::from_secs(seconds))
    });
    let seconds = notification
        .timeout
        .filter(|_| notification.shows_stop_countdown())
        .map_or(0..0, |timeout| 0..whole_seconds(timeout) + 1);
    NotificationLabels {
        open_anarlog: crate::i18n::t_static(locale, "Open Anarlog").into(),
        accept: crate::i18n::t_static(locale, "Accept").into(),
        options: crate::i18n::t_static(locale, "Options").into(),
        create_new_note: crate::i18n::t_static(locale, "Create New Note...").into(),
        show_less: crate::i18n::t_static(locale, "Show less").into(),
        close: crate::i18n::t_static(locale, "Close").into(),
        what: crate::i18n::t_static(locale, "What:").into(),
        time_zone: crate::i18n::t_static(locale, "Invitee Time Zone:").into(),
        who: crate::i18n::t_static(locale, "Who:").into(),
        location: crate::i18n::t_static(locale, "Where:").into(),
        started: crate::i18n::t_static(locale, "Started").into(),
        starting_soon: crate::i18n::t_static(locale, "Starting soon").into(),
        starting_in_minutes: (1..=minutes)
            .map(|minutes| starting_in_minutes(locale, minutes))
            .collect(),
        begins_in: crate::i18n::t_static(locale, "Begins in {time}").into(),
        stop_listening_in_seconds: seconds
            .map(|seconds| {
                crate::i18n::tf_for(
                    locale,
                    "Anarlog will stop listening in {seconds} seconds.",
                    &[("seconds", &seconds.to_string())],
                )
            })
            .collect(),
    }
}

pub fn starting_in_minutes(locale: &str, minutes: u64) -> String {
    if minutes == 1 {
        crate::i18n::t_static(locale, "Starting in 1 minute").to_owned()
    } else {
        crate::i18n::tf_for(
            locale,
            "Starting in {minutesUntil} minutes",
            &[("minutesUntil", &minutes.to_string())],
        )
    }
}

impl NativeNotifications {
    pub fn install_actions(send: Arc<dyn Fn(String, Action) + Send + Sync>) {
        #[cfg(target_os = "linux")]
        Self::install_portable_actions(send);
        #[cfg(target_os = "windows")]
        Self::install_portable_actions(send);
        #[cfg(target_os = "macos")]
        {
            let cb = send.clone();
            anlg_notification_macos::setup_collapsed_confirm_handler(move |key, _| {
                cb(key, Action::Confirm)
            });
            let cb = send.clone();
            anlg_notification_macos::setup_expanded_accept_handler(move |key, _| {
                cb(key, Action::Accept)
            });
            let cb = send.clone();
            anlg_notification_macos::setup_dismiss_handler(move |key, _| cb(key, Action::Dismiss));
            let cb = send.clone();
            anlg_notification_macos::setup_collapsed_timeout_handler(move |key, _| {
                cb(key, Action::Timeout)
            });
            let cb = send.clone();
            anlg_notification_macos::setup_option_selected_handler(move |key, index| {
                if let Ok(index) = usize::try_from(index) {
                    cb(key, Action::Option(index));
                }
            });
            anlg_notification_macos::setup_footer_action_handler(move |key, _| {
                send(key, Action::Footer)
            });
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn install_portable_actions(send: Arc<dyn Fn(String, Action) + Send + Sync>) {
        let cb = send.clone();
        native_notifications::setup_notification_confirm_handler(move |key| {
            cb(key, Action::Confirm)
        });
        let cb = send.clone();
        native_notifications::setup_notification_accept_handler(move |key| cb(key, Action::Accept));
        let cb = send.clone();
        native_notifications::setup_notification_dismiss_handler(move |key| {
            cb(key, Action::Dismiss)
        });
        let cb = send.clone();
        native_notifications::setup_notification_timeout_handler(move |key| {
            cb(key, Action::Timeout)
        });
        let cb = send.clone();
        native_notifications::setup_notification_option_selected_handler(move |key, index| {
            if let Ok(index) = usize::try_from(index) {
                cb(key, Action::Option(index));
            }
        });
        native_notifications::setup_notification_footer_action_handler(move |key| {
            send(key, Action::Footer)
        });
    }
}

pub fn dismiss_all() {
    #[cfg(target_os = "macos")]
    anlg_notification_macos::dismiss_all();
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    native_notifications::dismiss_all();
}

pub fn do_not_disturb() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::platform::process::command("defaults")
            .args([
                "read",
                "com.apple.controlcenter",
                "NSStatusItem Visible FocusModes",
            ])
            .output()
            .is_ok_and(|output| {
                output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "1"
            })
    }
    #[cfg(not(target_os = "macos"))]
    false
}

pub fn request_attention() {
    #[cfg(target_os = "macos")]
    {
        use objc2::{class, msg_send, runtime::AnyObject};
        const INFORMATIONAL_REQUEST: isize = 10;
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: isize = msg_send![app, requestUserAttention: INFORMATIONAL_REQUEST];
        }
    }
}

#[cfg(target_os = "linux")]
use anlg_notification_linux as native_notifications;
#[cfg(target_os = "windows")]
use anlg_notification_windows as native_notifications;

pub struct Notifications<A> {
    adapter: A,
    active: HashMap<Arc<str>, (Instant, Notification)>,
    recent: HashMap<Arc<str>, Instant>,
}

impl<A: NotificationAdapter> Notifications<A> {
    pub fn new(adapter: A) -> Self {
        Self {
            adapter,
            active: HashMap::new(),
            recent: HashMap::new(),
        }
    }

    pub fn show(&mut self, notification: Notification, now: Instant) -> Result<bool> {
        self.active
            .retain(|_, (time, _)| now.saturating_duration_since(*time) < Duration::from_secs(600));
        self.recent
            .retain(|_, time| now.saturating_duration_since(*time) < Duration::from_secs(60));
        let Some(key) = notification.key.as_deref() else {
            self.adapter.show(&notification)?;
            return Ok(true);
        };
        if self.recent.contains_key(key) {
            return Ok(false);
        }
        if self.active.len() >= 256 || self.recent.len() >= 256 {
            return Err(ServiceError::Busy);
        }
        self.adapter.show(&notification)?;
        let key: Arc<str> = key.into();
        self.recent.insert(key.clone(), now);
        self.active.insert(key, (now, notification));
        Ok(true)
    }

    pub fn action(
        &mut self,
        key: &str,
        action: Action,
        now: Instant,
    ) -> Result<NotificationContext> {
        let (time, notification) = self.active.get(key).ok_or(ServiceError::Conflict)?;
        if now.saturating_duration_since(*time) >= Duration::from_secs(600) {
            self.active.remove(key);
            return Err(ServiceError::Conflict);
        }
        let options = notification.options.as_ref().map_or(0, Vec::len);
        let action = match action {
            Action::Accept => notification.action,
            Action::Option(0) if options == 0 => {
                let menu = notification.action_menu.as_ref();
                Some(menu.ok_or(ServiceError::Conflict)?.action)
            }
            Action::Option(index) if options == 0 || index > options => {
                return Err(ServiceError::Conflict);
            }
            _ => None,
        };
        let context = NotificationContext {
            key: key.into(),
            source: notification.source.clone(),
            action,
        };
        self.active.remove(key);
        Ok(context)
    }
}

pub struct UnavailableNotifications;

impl NotificationAdapter for UnavailableNotifications {
    fn show(&mut self, _: &Notification) -> Result<()> {
        Err(ServiceError::Unsupported(
            "A native notification host with action callbacks is required".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use anlg_notification_interface::NotificationAction;

    use super::*;

    struct Host;
    impl NotificationAdapter for Host {
        fn show(&mut self, _: &Notification) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn context_survives_deduplication_and_invalid_actions_but_is_consumed_once() {
        let mut notifications = Notifications::new(Host);
        let notification = Notification::builder()
            .key("meeting")
            .title("Meeting")
            .message("Soon")
            .source(NotificationSource::Session {
                session_id: "session-1".into(),
            })
            .options(vec!["Join".into()])
            .build();
        let now = Instant::now();
        assert!(notifications.show(notification.clone(), now).unwrap());
        assert!(!notifications.show(notification.clone(), now).unwrap());
        assert!(
            notifications
                .action("meeting", Action::Option(9), now)
                .is_err()
        );
        assert!(
            matches!(notifications.action("meeting", Action::Accept, now).unwrap().source,
            Some(NotificationSource::Session { session_id }) if session_id == "session-1")
        );
        assert!(
            notifications
                .action("meeting", Action::Dismiss, now)
                .is_err()
        );
        assert!(
            notifications
                .show(notification, now + Duration::from_secs(61))
                .unwrap()
        );
        assert!(
            notifications
                .action("meeting", Action::Timeout, now + Duration::from_secs(662))
                .is_err()
        );

        let calendar = || {
            Notification::builder()
                .title("Meeting")
                .message("Soon")
                .source(NotificationSource::CalendarEvent {
                    event_id: "event-1".into(),
                })
                .action(NotificationAction::JoinAndRecord)
        };
        let menu = calendar().action_menu("Open meeting", NotificationAction::OpenMeeting);
        let mic = Notification::builder()
            .title("Meeting detected")
            .message("")
            .options(vec!["Standup".into()]);
        for notification in [
            menu.key("menu").build(),
            calendar().key("plain").build(),
            mic.key("mic").build(),
        ] {
            notifications.show(notification, now).unwrap();
        }
        for (key, index, chosen) in [
            ("menu", 1, None),
            ("menu", 0, Some(Some(NotificationAction::OpenMeeting))),
            ("menu", 0, None),
            ("plain", 0, None),
            ("mic", 2, None),
            ("mic", 1, Some(None)),
        ] {
            let context = notifications.action(key, Action::Option(index), now).ok();
            assert_eq!(
                context.map(|context| context.action),
                chosen,
                "{key} {index}"
            );
        }
    }

    #[test]
    fn native_labels_cover_every_countdown_value_in_the_requested_locale() {
        use anlg_notification_interface::NotificationCountdown;
        let now = 1_700_000_000;
        let notification = Notification::builder()
            .title("Standup")
            .message("")
            .start_time(now + 5 * 60)
            .timeout(Duration::from_secs(30))
            .countdown(NotificationCountdown::StopListening)
            .build();
        assert_eq!(
            labels(&notification, "en", now),
            NotificationLabels::english()
        );
        let zh = labels(&notification, "zh-CN", now);
        assert_eq!(zh.close, "关闭");
        assert_eq!(zh.starting_in_minutes.len(), 5);
        assert_eq!(zh.starting_in_minutes[4], "5 分钟后开始");
        assert_eq!(zh.stop_listening_in_seconds.len(), 31);
    }

    #[test]
    fn unavailable_native_host_never_records_success() {
        let mut notifications = Notifications::new(UnavailableNotifications);
        let notification = Notification::builder()
            .key("x")
            .title("Title")
            .message("Message")
            .build();
        assert!(matches!(
            notifications.show(notification, Instant::now()),
            Err(ServiceError::Unsupported(_))
        ));
        assert!(notifications.active.is_empty());
        assert!(notifications.recent.is_empty());
    }
}
