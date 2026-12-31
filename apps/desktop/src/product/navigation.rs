#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    pub terms: &'static [&'static str],
    pub requires_pro: bool,
}

const fn page_entry(
    id: &'static str,
    group: &'static str,
    label: &'static str,
    icon: &'static str,
    terms: &'static [&'static str],
    requires_pro: bool,
) -> Page {
    Page {
        id,
        group,
        label,
        icon,
        terms,
        requires_pro,
    }
}

pub const PAGES: &[Page] = &[
    page_entry(
        "app",
        "App",
        "General",
        "product/Settings02Icon.svg",
        &[
            "Start Anarlog at login",
            "Download updates automatically",
            "Install updates automatically",
            "Restart automatically to install updates",
            "Automatically install updates",
            "Show in Dock",
            "Show app in Dock",
            "Show in menu bar",
            "Show in system tray",
            "Show tray icon",
            "Language & Region",
            "Language",
            "Main language",
            "Other languages in your meetings",
            "Additional spoken languages",
            "Appearance",
            "Theme",
            "Light",
            "Dark",
            "System",
            "Full width",
            "Use 24-hour time",
            "Timezone",
            "Week starts on",
            "Notes list",
            "Folder",
            "Tags",
            "App icon",
            "About",
            "What's new",
            #[cfg(target_os = "linux")]
            "Documentation",
            #[cfg(target_os = "linux")]
            "Report a Bug",
            #[cfg(target_os = "linux")]
            "Suggest a Feature",
            #[cfg(target_os = "linux")]
            "Quit Anarlog",
        ],
        false,
    ),
    page_entry(
        "notifications",
        "App",
        "Notifications",
        "product/BellIcon.svg",
        &[
            "Allow notifications",
            "Disable all notifications",
            "Summary ready",
            "Summary complete",
            "Sync finished",
            "Cloud sync complete",
            "Upcoming meetings",
            "Event notifications",
            "Recording reminders",
            "Recording status prompts",
            "Play a sound when a summary or sync finishes",
            "Completion sound",
            "Bounce the app icon",
            "Bounce app icon",
            "Stay quiet during Do Not Disturb",
            "Respect Do-Not-Disturb mode",
        ],
        false,
    ),
    page_entry(
        "permissions",
        "App",
        "Permissions",
        "product/HandIcon.svg",
        &[
            "System permissions",
            "Microphone",
            "System audio",
            #[cfg(target_os = "macos")]
            "Screen recording (optional)",
            #[cfg(target_os = "macos")]
            "Accessibility",
            #[cfg(target_os = "macos")]
            "Calendar",
        ],
        false,
    ),
    page_entry(
        "shortcuts",
        "App",
        "Shortcuts",
        "product/KeyboardIcon.svg",
        &[
            "Keyboard shortcuts",
            "In any app",
            "Global shortcut",
            "Dictation shortcut",
            "Fn / Globe",
            "Right Command",
            "Recording shortcut",
            "In Anarlog",
            "New note and start recording",
            "Search",
            "Show or hide chat",
            "Show or hide the sidebar",
            "Back",
            "Forward",
            "Zoom in",
            "Zoom out",
            "Actual size",
            "In a note",
            "Find",
            "Find and replace",
            "Previous or next tab",
            "Play or pause the recording in Transcript",
            "Formatting",
            "Bold",
            "Italic",
            "Underline",
            "Strikethrough",
            "Highlight",
            "Inline code",
            "Heading",
            "Body text",
            "Bulleted list",
            "Numbered list",
            "Checklist",
            "Quote",
        ],
        false,
    ),
    page_entry(
        "meetings",
        "Recording",
        "Meetings",
        "product/Video01Icon.svg",
        &[
            "Privacy",
            "Who can open new meeting notes",
            "Default sharing",
            "Upcoming meetings",
            "Prepare a brief before meetings",
            "Record scheduled meetings automatically",
            "Start when meeting begins",
            "Open the meeting link when recording starts",
            "Join scheduled meetings",
            "Stop recording when the meeting ends",
            "Stop when meeting ends",
            "Ask to record when a call starts",
            "Record calls automatically in new notes",
            "Microphone detection",
            "Post a recording notice in the meeting chat",
            "Post recording disclosure in meeting chat",
            "Memos",
            "Save the meeting chat to Memos",
            "Capture meeting chat in Memos",
            "Save shared screens to Memos",
            "Capture shared screens in Memos",
            "Show the floating recording bar",
            "Show floating bar",
            "Summarize meetings automatically",
            "Automatic summary",
            "Audio",
            "Microphone",
            "Ask after the microphone is in use for",
            "Detection delay",
            "Apps to ignore",
            "Exclude apps from detection",
            "Anarlog Camera",
        ],
        false,
    ),
    page_entry(
        "dictation",
        "Recording",
        "Dictation",
        "product/Mic01Icon.svg",
        &[
            "Enable dictation",
            "Microphone",
            "Live transcript preview",
            "Hands-free dictation",
            "Speech-to-text",
            "Click here, then use your dictation shortcut.",
            "Last dictation",
        ],
        true,
    ),
    page_entry(
        "transcription",
        "AI",
        "Voice",
        "product/AudioWaveformIcon.svg",
        &[
            "AI",
            "Transcription",
            "Model",
            "Model being used",
            "Your own providers",
            "Configure Providers",
            "Add model",
            "Add a provider",
            "API Key",
            "Vocabulary",
            "Dictionary",
            "Add names, jargon, or product terms to prefer",
            "On-device models",
            "Local models",
            "Manage local models",
        ],
        false,
    ),
    page_entry(
        "intelligence",
        "AI",
        "Intelligence",
        "product/SparkleIcon.svg",
        &[
            "AI",
            "Summaries and chat",
            "Model",
            "Model being used",
            "Your own providers",
            "Configure Providers",
            "Add model",
            "Add a provider",
            "API Key",
            "Reasoning effort",
            "On-device models",
            "Local models",
        ],
        false,
    ),
    page_entry(
        "privacy",
        "Data",
        "Privacy and data",
        "product/ShieldCheckIcon.svg",
        &[
            "Privacy",
            "Shared with Anarlog",
            "Share usage data",
            "Share error reports",
            "Send sanitized crash and error reports to help improve Anarlog.",
            "On this device",
            "Keep recordings",
            "Audio file retention",
            "Choose how long recordings stay on this device.",
            "Require unlocking to open Anarlog",
            "Lock app",
            "Storage",
            "Data location",
            "Notes database",
            "Export location",
        ],
        false,
    ),
    page_entry(
        "sync",
        "Data",
        "Sync",
        "product/RefreshIcon.svg",
        &[
            "Notes and sync",
            "Cloud sync",
            "Where notes are kept",
            "New notes",
            "Devices",
            "Sync now",
            "Use recovery key instead",
        ],
        true,
    ),
    page_entry(
        "developers",
        "Data",
        "Integrations",
        "product/CodeIcon.svg",
        &[
            "Connected apps",
            "Calendars",
            "CRM",
            "Import notes",
            "Imports",
            "Automations",
            "Developers",
            "CLI & MCP",
            "Anarlog CLI",
            "MCP server",
            "Agent skills",
            "Cloud API & Connectors",
            "Cloud API keys",
            "Webhooks",
        ],
        false,
    ),
    page_entry(
        "profile",
        "Account",
        "Profile",
        "product/UserIcon.svg",
        &[
            "Account",
            "Your info",
            "Name",
            "Edit in Contacts",
            "Sign in",
            "Sign-in",
            "Sign-in email",
            "Sign-in methods",
            "Connected accounts",
            "Manage sign-in methods",
            "Sign out",
            "Activity",
            "Your insights",
        ],
        false,
    ),
    page_entry(
        "plan",
        "Account",
        "Plan and billing",
        "product/CreditCardIcon.svg",
        &[
            "Billing",
            "Your plan",
            "Plan limits",
            "Compare plans",
            "Manage billing",
            "Add payment method",
            "Start free trial",
            "Get Pro",
            "Earn free months",
            "Invite friends",
        ],
        false,
    ),
    page_entry(
        "team",
        "Account",
        "Team",
        "product/UserGroupIcon.svg",
        &[
            "Teams",
            "Members",
            "Join automatically with a work email",
            "Policies",
        ],
        true,
    ),
    page_entry(
        "folders",
        "Library",
        "Folders",
        "workspace/Folder01Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "calendar",
        "Library",
        "Calendar",
        "workspace/Calendar03Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "contacts",
        "Library",
        "Contacts",
        "workspace/UsersIcon.svg",
        &[],
        false,
    ),
    page_entry(
        "templates",
        "Library",
        "Templates",
        "workspace/FileTextIcon.svg",
        &[],
        false,
    ),
    page_entry(
        "referrals",
        "Account",
        "Invite friends",
        "workspace/UsersIcon.svg",
        &["Free months earned"],
        false,
    ),
    page_entry(
        "insights",
        "Account",
        "Insights",
        "product/ChartLineData01Icon.svg",
        &["Hours transcribed", "Daily conversations"],
        false,
    ),
    page_entry(
        "automations",
        "Workspace",
        "Automations",
        "workspace/ZapIcon.svg",
        &[],
        true,
    ),
    page_entry(
        "imports",
        "Data",
        "Imports",
        "product/Download01Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "crm",
        "Data",
        "CRM",
        "product/Building03Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "changelog",
        "Advanced",
        "Release notes",
        "workspace/FileTextIcon.svg",
        &[],
        false,
    ),
];

pub const GROUPS: &[&str] = &["Account", "App", "Recording", "AI", "Data", "Library"];

const ADVANCED: &[(&str, &[&str])] = &[
    ("app", &["Notes list", "Folder", "Tags", "App icon"]),
    (
        "notifications",
        &[
            "Sync finished",
            "Cloud sync complete",
            "Bounce the app icon",
            "Bounce app icon",
            "Stay quiet during Do Not Disturb",
            "Respect Do-Not-Disturb mode",
        ],
    ),
    (
        "meetings",
        &[
            "Ask after the microphone is in use for",
            "Detection delay",
            "Apps to ignore",
            "Exclude apps from detection",
            "Anarlog Camera",
        ],
    ),
    ("team", &["Join automatically with a work email"]),
    (
        "developers",
        &[
            "CLI & MCP",
            "Anarlog CLI",
            "MCP server",
            "Agent skills",
            "Webhooks",
        ],
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiPage {
    Voice,
    Intelligence,
}

impl AiPage {
    pub const ALL: [Self; 2] = [Self::Voice, Self::Intelligence];

    pub fn of(page: Page) -> Option<Self> {
        Self::ALL.into_iter().find(|ai| ai.id() == page.id)
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Voice => "transcription",
            Self::Intelligence => "intelligence",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Voice => "Used for dictation and meetings.",
            Self::Intelligence => "Used for summaries and chat.",
        }
    }
}

pub fn in_sidebar(page: Page) -> bool {
    !matches!(
        page.id,
        "changelog" | "referrals" | "insights" | "imports" | "crm" | "automations"
    )
}

pub fn former_labels(page: Page) -> &'static [&'static str] {
    match page.id {
        "app" => &["Appearance"],
        "profile" => &["Account and billing"],
        "plan" => &["Account and billing"],
        "permissions" => &["System permissions"],
        "sync" => &["Notes and sync"],
        "developers" => &["Developers"],
        "transcription" => &["AI", "Transcription", "Dictionary"],
        "intelligence" => &["AI", "Summaries and chat"],
        "team" => &["Teams"],
        _ => &[],
    }
}

pub fn opens_workspace(page: Page) -> bool {
    matches!(
        page.id,
        "folders" | "calendar" | "contacts" | "templates" | "automations"
    )
}

pub fn page(id: &str) -> Page {
    if id == "todo" {
        return page_entry("todo", "Workspace", "Todo", "", &[], false);
    }
    let id = match id {
        "data" => "imports",
        "ai" | "voice" | "dictionary" | "personalization" => "transcription",
        "audio" => "meetings",
        "appearance" => "app",
        "stats" => "insights",
        "account" => "profile",
        "billing" => "plan",
        "keyboard" | "hotkeys" => "shortcuts",
        id => id,
    };
    let find = |id: &str| PAGES.iter().find(|page| page.id == id).copied();
    find(id).or_else(|| find("app")).unwrap_or(PAGES[0])
}

const WORD_TERMS: &[(&str, &[&str])] = &[("shortcuts", &["Settings", "Heading 1–6", "Code block"])];

pub fn matches(page: Page, query: &str, locale: &str) -> bool {
    let words = WORD_TERMS
        .iter()
        .find(|(id, _)| *id == page.id)
        .map(|(_, terms)| search_text(terms.iter(), locale))
        .unwrap_or_default();
    let text = search_text([page.group, page.label].iter().chain(page.terms), locale);
    let folded = crate::i18n::label_folds(locale)
        .iter()
        .map(|fold| (fold, fold(&text), fold(&words)))
        .collect::<Vec<_>>();
    query.split_whitespace().all(|term| {
        folded.iter().any(|(fold, text, words)| {
            let term = fold(term);
            text.contains(&term)
                || words.match_indices(&term).any(|(at, _)| {
                    words[..at]
                        .chars()
                        .next_back()
                        .is_none_or(|before| !before.is_ascii_alphanumeric())
                })
        })
    })
}

pub fn opens_advanced(page: Page, query: &str, locale: &str) -> bool {
    matches(page, query, locale)
        && ADVANCED
            .iter()
            .find(|(id, _)| *id == page.id)
            .is_some_and(|(_, terms)| {
                query
                    .split_whitespace()
                    .any(|word| matches_terms(terms.iter(), word, locale))
            })
}

fn matches_terms<'a>(
    entries: impl Iterator<Item = &'a &'static str>,
    query: &str,
    locale: &str,
) -> bool {
    let text = search_text(entries, locale);
    query
        .split_whitespace()
        .all(|term| crate::i18n::label_contains(&text, term, locale))
}

fn search_text<'a>(entries: impl Iterator<Item = &'a &'static str>, locale: &str) -> String {
    let locale = crate::i18n::resolve_display_locale(locale);
    let mut parts: Vec<&str> = Vec::with_capacity(entries.size_hint().0 * 2);
    for &entry in entries {
        parts.push(entry);
        let translated = crate::i18n::t_static(locale, entry);
        if translated != entry {
            parts.push(translated);
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found_in(query: &str, locale: &str) -> Vec<&'static str> {
        PAGES
            .iter()
            .filter(|page| matches(**page, query, locale))
            .map(|page| page.id)
            .collect()
    }

    fn found(query: &str) -> Vec<&'static str> {
        found_in(query, crate::i18n::SOURCE_LOCALE)
    }

    #[test]
    fn aliases_resolve_like_shipping_navigation() {
        for (alias, canonical) in [
            ("data", "imports"),
            ("ai", "transcription"),
            ("voice", "transcription"),
            ("dictionary", "transcription"),
            ("personalization", "transcription"),
            ("audio", "meetings"),
            ("appearance", "app"),
            ("stats", "insights"),
            ("account", "profile"),
            ("billing", "plan"),
            ("keyboard", "shortcuts"),
        ] {
            assert_eq!(page(alias), page(canonical));
        }
        assert_eq!(page("permissions").id, "permissions");
        assert_eq!(page("unknown").id, "app");
    }

    #[test]
    fn search_finds_pages_by_the_controls_they_contain() {
        assert_eq!(found("dock"), ["app"]);
        assert_eq!(found(" 24-HOUR "), ["app"]);
        assert_eq!(
            found("api key"),
            ["transcription", "intelligence", "developers"]
        );
        assert_eq!(found("dictionary"), ["transcription"]);
        assert_eq!(found("reasoning effort"), ["intelligence"]);
        assert_eq!(found("summaries"), ["intelligence"]);
        assert_eq!(found("teams"), ["team"]);
        assert_eq!(found("sign out"), ["profile"]);
        assert_eq!(found("manage billing"), ["plan"]);
        assert_eq!(found("global shortcut"), ["shortcuts"]);
        assert_eq!(found("recording shortcut").first(), Some(&"shortcuts"));
        assert_eq!(found("dictation shortcut"), ["shortcuts", "dictation"]);
        assert_eq!(found("brief"), ["meetings"]);
        assert_eq!(found("app lock"), ["privacy"]);
        assert_eq!(found("cuts"), ["shortcuts"]);
        assert_eq!(found("phone"), ["permissions", "meetings", "dictation"]);
        assert_eq!(found("retention"), ["privacy"]);
        assert_eq!(found("data location"), ["privacy"]);
        assert_eq!(found("speech-to-text"), ["dictation"]);
        assert_eq!(found("notes and sync"), ["sync"]);
        assert_eq!(found("policies"), ["team"]);
        assert_eq!(
            found("microphone"),
            ["permissions", "meetings", "dictation"]
        );
        assert_eq!(found("system permissions"), ["permissions"]);
        assert!(found("no such setting").is_empty());
        assert_eq!(found("").len(), PAGES.len());
    }

    #[test]
    fn search_naming_an_advanced_row_opens_advanced() {
        let general = page("app");
        assert!(opens_advanced(general, "tags", crate::i18n::SOURCE_LOCALE));
        assert!(opens_advanced(
            general,
            "general tags",
            crate::i18n::SOURCE_LOCALE
        ));
        assert!(opens_advanced(
            general,
            "app icon",
            crate::i18n::SOURCE_LOCALE
        ));
        assert!(!opens_advanced(general, "tray", crate::i18n::SOURCE_LOCALE));
        assert!(!opens_advanced(general, "week", crate::i18n::SOURCE_LOCALE));
        assert!(!opens_advanced(
            general,
            "general",
            crate::i18n::SOURCE_LOCALE
        ));
        assert!(!opens_advanced(general, " ", crate::i18n::SOURCE_LOCALE));
        assert_eq!(found("detection"), ["meetings"]);
        assert!(opens_advanced(
            page("meetings"),
            "detection",
            crate::i18n::SOURCE_LOCALE
        ));
    }

    #[test]
    fn search_matches_translated_controls_and_keeps_english_terms_searchable() {
        assert_eq!(found_in("기본 언어", "ko"), ["app"]);
        assert_eq!(found_in("Main language", "ko"), ["app"]);
        assert_eq!(found_in("앱 기본 언어", "ko"), ["app"]);
        assert_eq!(found_in("회의가 시작되면", "ko"), ["meetings"]);
        assert_eq!(found_in("メイン言語", "ja"), ["app"]);
        assert_eq!(found_in("地域", "ja"), ["app"]);
        assert!(found_in("기본 언어", "en").is_empty());
    }

    #[test]
    fn search_ignores_case_of_turkish_and_azerbaijani_dotted_and_dotless_i() {
        for (query, locale, page) in [
            ("BİLDİRİMLER", "tr", "notifications"),
            ("KULLANIM", "tr", "privacy"),
            ("DİL", "tr-TR", "app"),
            ("BİLDİRİŞLƏR", "az", "notifications"),
            ("istifadə", "az", "privacy"),
            ("DANIŞIQ", "az", "app"),
            ("NOTIFICATIONS", "tr", "notifications"),
            ("api", "az", "developers"),
        ] {
            assert!(
                found_in(query, locale).contains(&page),
                "{query} in {locale}"
            );
        }
        assert!(found("BİLDİRİMLER").is_empty());
    }
}
