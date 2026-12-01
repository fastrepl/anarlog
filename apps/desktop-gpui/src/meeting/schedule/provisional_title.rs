//! A provisional title for an untitled note when its recording starts: the meeting's name from
//! the call window's title, else "<App> · <date> · <time>".
//!
//! The fallback is recognized by its shape ([`is_fallback`]) rather than a stored marker: it
//! needs no schema change, survives sync and export, and a title the user edits no longer
//! matches, so their edit is kept.

use chrono::NaiveDateTime;

use super::apps::{BROWSER_APP_IDS, Inspection, MeetingPlatform, MicApp};

const PLACEHOLDERS: [&str; 7] = [
    "untitled",
    "untitled note",
    "untitled meeting",
    "untitled event",
    "new note",
    "new meeting",
    "note",
];

/// Whether `title` is empty or a placeholder the app gives a note created without one.
pub fn is_untitled(title: &str) -> bool {
    let title = title.trim().to_lowercase();
    title.is_empty() || PLACEHOLDERS.contains(&title.as_str())
}

const SEPARATOR: &str = " · ";

/// "Zoom · 2026-11-30 · 13:24". Numeric date and 24-hour time read the same in every locale.
pub fn fallback_title(app: &str, at: NaiveDateTime) -> String {
    format!(
        "{}{SEPARATOR}{}{SEPARATOR}{}",
        app.trim(),
        at.format("%Y-%m-%d"),
        at.format("%H:%M")
    )
}

/// Whether `title` has the shape [`fallback_title`] writes.
pub fn is_fallback(title: &str) -> bool {
    let parts: Vec<&str> = title.trim().split(SEPARATOR).collect();
    let [app, date, time] = parts.as_slice() else {
        return false;
    };
    !app.trim().is_empty()
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
        && chrono::NaiveTime::parse_from_str(time, "%H:%M").is_ok()
}

/// Window titles that only name the app or one of its screens.
const GENERIC: &[&str] = &[
    "microsoft teams",
    "teams",
    "meeting",
    "meetings",
    "meet now",
    "zoom",
    "zoom meeting",
    "zoom workplace",
    "zoom webinar",
    "google meet",
    "meet",
    "chat",
    "calendar",
    "activity",
    "calls",
    "new tab",
    "slack",
    "huddle",
    "webex",
    "discord",
    "facetime",
    "whatsapp",
];

/// App and browser names that window titles carry around the meeting's name.
const APP_NAMES: &[&str] = &[
    "Microsoft Teams",
    "Microsoft Teams (work or school)",
    "Teams",
    "Zoom Workplace",
    "Zoom Meeting",
    "Zoom",
    "Google Meet",
    "Webex",
    "Slack",
    "Discord",
    "Google Chrome",
    "Chrome",
    "Microsoft Edge",
    "Edge",
    "Safari",
    "Mozilla Firefox",
    "Firefox",
    "Brave",
    "Arc",
    "Vivaldi",
    "Opera",
];
/// Browsers add a profile name after their own, so the title is cut at the browser name.
const BROWSER_NAMES: &[&str] = &[
    "Google Chrome",
    "Microsoft Edge",
    "Mozilla Firefox",
    "Safari",
    "Brave",
    "Vivaldi",
];
const SEPARATORS: &[&str] = &[" | ", " - ", " – ", " — "];
const MEET_PREFIXES: &[&str] = &["Meet - ", "Meet – ", "Meet — ", "Meet: "];
const MAX_CHARS: usize = 120;

fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

fn strip_suffix_ci<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let start = value.len().checked_sub(suffix.len())?;
    let tail = value.get(start..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &value[..start])
}

fn rfind_ci(value: &str, needle: &str) -> Option<usize> {
    (0..=value.len().checked_sub(needle.len())?)
        .rev()
        .find(|&index| {
            value
                .get(index..index + needle.len())
                .is_some_and(|slice| slice.eq_ignore_ascii_case(needle))
        })
}

fn is_meet_code(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .zip([3, 4, 3])
            .all(|(part, len)| part.len() == len && part.chars().all(|c| c.is_ascii_lowercase()))
}

fn is_url(value: &str) -> bool {
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    if value.contains("://") || value.to_ascii_lowercase().starts_with("www.") {
        return true;
    }
    let host = value.split('/').next().unwrap_or_default();
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.chars().all(|c| c.is_ascii_alphabetic()))
}

fn is_generic(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    lower.chars().count() < 3
        || !lower.chars().any(char::is_alphanumeric)
        || GENERIC.contains(&lower.as_str())
        || is_untitled(&lower)
        || is_meet_code(&lower)
        || is_url(&lower)
}

/// The meeting's name in a meeting app's window title, without app and browser names, or
/// `None` when what is left only names the app.
pub fn clean_window_title(raw: &str) -> Option<String> {
    // Edge puts a zero-width character in its name; bidi marks are invisible too.
    let visible: String = raw
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
            )
        })
        .collect();
    let mut title = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    for browser in BROWSER_NAMES {
        for separator in SEPARATORS {
            if let Some(index) = rfind_ci(&title, &format!("{separator}{browser}")) {
                title.truncate(index);
            }
        }
    }
    loop {
        let before = title.clone();
        for name in APP_NAMES {
            for separator in SEPARATORS {
                if let Some(rest) = strip_suffix_ci(&title, &format!("{separator}{name}")) {
                    title = rest.trim().to_owned();
                }
                if let Some(rest) = strip_prefix_ci(&title, &format!("{name}{separator}")) {
                    title = rest.trim().to_owned();
                }
            }
        }
        for prefix in MEET_PREFIXES {
            if let Some(rest) = strip_prefix_ci(&title, prefix) {
                title = rest.trim().to_owned();
            }
        }
        title = title
            .trim_matches(|c: char| c.is_whitespace() || matches!(c, '|' | '-' | '–' | '—' | '·'))
            .to_owned();
        if title == before {
            break;
        }
    }
    if is_generic(&title) {
        return None;
    }
    if title.chars().count() > MAX_CHARS {
        title = title
            .chars()
            .take(MAX_CHARS)
            .collect::<String>()
            .trim_end()
            .to_owned();
    }
    Some(title)
}

fn platform_name(platform: &MeetingPlatform) -> Option<&'static str> {
    Some(match platform {
        MeetingPlatform::Zoom => "Zoom",
        MeetingPlatform::GoogleMeet => "Google Meet",
        MeetingPlatform::MicrosoftTeams => "Teams",
        MeetingPlatform::Slack => "Slack",
        MeetingPlatform::Discord => "Discord",
        MeetingPlatform::Webex => "Webex",
        MeetingPlatform::Unknown => return None,
    })
}

fn short_app_name(name: String) -> String {
    match name.as_str() {
        "Microsoft Teams" | "Microsoft Teams (work or school)" | "Microsoft Teams classic" => {
            "Teams".into()
        }
        "zoom.us" | "Zoom Workplace" => "Zoom".into(),
        _ => name,
    }
}

/// Windows on a call or of an app that triggered the capture, the capture's own apps first.
fn candidates<'a>(inspections: &'a [Inspection], triggers: &[String]) -> Vec<&'a Inspection> {
    let mut found: Vec<&Inspection> = inspections
        .iter()
        .filter(|inspection| inspection.active_call || triggers.contains(&inspection.app.id))
        .collect();
    found.sort_by_key(|inspection| {
        (
            !triggers.contains(&inspection.app.id),
            !inspection.active_call,
            inspection.platform == MeetingPlatform::Unknown,
        )
    });
    found
}

/// The meeting's name from the call window's title.
pub fn meeting_window_title(inspections: &[Inspection], triggers: &[String]) -> Option<String> {
    candidates(inspections, triggers)
        .into_iter()
        .find_map(|inspection| {
            inspection
                .window_title
                .as_deref()
                .and_then(clean_window_title)
        })
}

/// The meeting app's name for the fallback: the platform seen on a call window, else the app
/// that triggered the capture. A browser alone does not tell which service it is.
pub fn meeting_app_name(
    inspections: &[Inspection],
    triggers: &[String],
    mic: &[MicApp],
) -> Option<String> {
    if let Some(name) = candidates(inspections, triggers)
        .into_iter()
        .find_map(|inspection| platform_name(&inspection.platform))
    {
        return Some(name.into());
    }
    triggers
        .iter()
        .filter(|id| !BROWSER_APP_IDS.contains(&id.as_str()))
        .find_map(|id| {
            let app = mic
                .iter()
                .find(|app| &app.id == id)
                .cloned()
                .unwrap_or_else(|| MicApp::new(id.clone(), String::new()));
            let name = crate::meeting::automation::apps::display_name(&app);
            let name = name.trim();
            (!name.is_empty()).then(|| short_app_name(name.to_owned()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::schedule::apps::{MeetingApp, MeetingSurface};

    fn inspection(
        id: &str,
        platform: MeetingPlatform,
        active_call: bool,
        title: &str,
    ) -> Inspection {
        Inspection {
            active_call,
            app: MeetingApp {
                id: id.into(),
                name: id.into(),
            },
            pid: 1,
            platform,
            surface: MeetingSurface::Native,
            accessibility_trusted: true,
            window_title: Some(title.into()),
            remote_screen_share: false,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn window_titles_keep_only_the_meeting_name() {
        for (raw, expected) in [
            (
                "Quarterly roadmap review | Microsoft Teams",
                Some("Quarterly roadmap review"),
            ),
            ("Microsoft Teams - Weekly sync", Some("Weekly sync")),
            (
                "Meet - Product review - Google Chrome - Work",
                Some("Product review"),
            ),
            ("Kickoff - Microsoft\u{200B} Edge", Some("Kickoff")),
            ("Meeting | Microsoft Teams", None),
            ("Zoom Workplace", None),
            ("Meet - abc-defg-hij - Google Chrome", None),
            ("meet.google.com/abc-defg-hij", None),
        ] {
            assert_eq!(clean_window_title(raw).as_deref(), expected, "{raw:?}");
        }
    }

    #[test]
    fn fallback_titles_are_recognized_until_edited() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 11, 30)
            .unwrap()
            .and_hms_opt(9, 5, 0)
            .unwrap();
        let title = fallback_title("Teams", at);
        assert_eq!(title, "Teams · 2026-11-30 · 09:05");
        assert!(is_fallback(&title));
        assert!(!is_fallback("Teams · 2026-11-30 · 09:05 standup"));
        assert!(!is_fallback("Roadmap · Acme · Q3"));
    }

    #[test]
    fn the_capture_app_names_the_fallback_when_its_window_says_nothing() {
        let triggers = vec!["com.microsoft.teams2".to_owned()];
        let not_ready = vec![
            inspection("us.zoom.xos", MeetingPlatform::Zoom, false, "Design review"),
            inspection(
                "com.microsoft.teams2",
                MeetingPlatform::MicrosoftTeams,
                true,
                "Microsoft Teams",
            ),
        ];
        assert_eq!(meeting_window_title(&not_ready, &triggers), None);
        assert_eq!(
            meeting_app_name(&not_ready, &triggers, &[]).as_deref(),
            Some("Teams")
        );
        assert_eq!(
            meeting_app_name(&[], &["com.google.Chrome".to_owned()], &[]),
            None
        );
    }
}
