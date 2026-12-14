/// One entry of the settings sidebar, mirroring `apps/desktop/src/sidebar/settings-nav-groups.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    /// Labels of the controls on the page, so search finds a page by what it contains.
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
            "Install updates automatically",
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
            "Use 24-hour time",
            "Timezone",
            "Week starts on",
            "Notes list",
            "Folder",
            "Tags",
            "App icon",
            "Storage",
            "Data location",
            "Export location",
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
        "meetings",
        "App",
        "Meetings",
        "product/Video01Icon.svg",
        &[
            "Who can open new meeting notes",
            "Default sharing",
            "Record scheduled meetings automatically",
            "Start when meeting begins",
            "Open the meeting link when recording starts",
            "Join scheduled meetings",
            "Stop recording when the meeting ends",
            "Stop when meeting ends",
            "Ask to record when a call starts",
            "Microphone detection",
            "Post a recording notice in the meeting chat",
            "Post recording disclosure in meeting chat",
            "Save the meeting chat to Memos",
            "Capture meeting chat in Memos",
            "Save shared screens to Memos",
            "Capture shared screens in Memos",
            "Show the floating recording bar",
            "Show floating bar",
            "Recording shortcut",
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
        "ai",
        "App",
        "AI",
        "product/SparkleIcon.svg",
        &[
            "Transcription",
            "Intelligence",
            "Model",
            "Model being used",
            "Your own providers",
            "Configure Providers",
            "Add a provider",
            "API Key",
            "Reasoning effort",
            "Vocabulary",
            "Dictionary",
            "Add names, jargon, or product terms to prefer",
            "Advanced",
            "Local models",
            "Manage local models",
            "On-device models",
        ],
        false,
    ),
    page_entry(
        "dictation",
        "App",
        "Dictation",
        "product/Mic01Icon.svg",
        &[
            "Enable dictation",
            "Microphone",
            "Live transcript preview",
            "Hands-free dictation",
            "Click here, then use your dictation shortcut.",
            "Last dictation",
        ],
        true,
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
        "privacy",
        "App",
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
            "Permissions",
            "Microphone",
            "System audio",
            "Accessibility",
            "Calendar",
        ],
        false,
    ),
    page_entry(
        "sync",
        "App",
        "Notes and sync",
        "product/RefreshIcon.svg",
        &[
            "Cloud sync",
            "Devices",
            "Sync now",
            "Use recovery key instead",
        ],
        true,
    ),
    page_entry(
        "developers",
        "App",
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
        "account",
        "Account",
        "Account and billing",
        "product/UserIcon.svg",
        &[
            "Account",
            "Your info",
            "Connected accounts",
            "Manage sign-in methods",
            "Sign out",
            "Billing",
            "Your plan",
            "Manage billing",
            "Add payment method",
            "Invite friends",
            "Your insights",
        ],
        false,
    ),
    // Shipping unlocks Teams once the account already belongs to a workspace.
    page_entry(
        "team",
        "Account",
        "Team",
        "product/UserGroupIcon.svg",
        &["Teams", "Members", "Join automatically with a work email"],
        true,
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
        "folders",
        "App",
        "Folders",
        "workspace/Folder01Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "calendar",
        "App",
        "Calendar",
        "workspace/Calendar03Icon.svg",
        &[],
        false,
    ),
    page_entry(
        "contacts",
        "App",
        "Contacts",
        "workspace/UsersIcon.svg",
        &[],
        false,
    ),
    page_entry(
        "templates",
        "App",
        "Templates",
        "workspace/FileTextIcon.svg",
        &[],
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

/// Search terms of the rows each page keeps under its collapsed Advanced group.
const ADVANCED: &[(&str, &[&str])] = &[
    (
        "app",
        &[
            "Timezone",
            "Week starts on",
            "Notes list",
            "Folder",
            "Tags",
            "App icon",
            "Storage",
            "Data location",
            "Export location",
        ],
    ),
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

/// The AI page's tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiTab {
    #[default]
    Transcription,
    Intelligence,
    /// On-device models, to download, start or delete them.
    Advanced,
}

impl AiTab {
    pub const ALL: [Self; 3] = [Self::Transcription, Self::Intelligence, Self::Advanced];

    pub fn id(self) -> &'static str {
        match self {
            Self::Transcription => "ai-tab-transcription",
            Self::Intelligence => "ai-tab-intelligence",
            Self::Advanced => "ai-tab-advanced",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Transcription => "Transcription",
            Self::Intelligence => "Intelligence",
            Self::Advanced => "Advanced",
        }
    }

    /// What the tab's models are used for, shown on hover.
    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Transcription => "Used for dictation and meetings.",
            Self::Intelligence => "Used for summaries and chat.",
            Self::Advanced => "On-device models",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Transcription => "editor/TranscriptAudioIcon.svg",
            Self::Intelligence => "editor/SparkleIcon.svg",
            Self::Advanced => "product/Download01Icon.svg",
        }
    }

    /// Search terms of the rows only this tab holds.
    fn terms(self) -> &'static [&'static str] {
        match self {
            Self::Transcription => &[
                "Transcription",
                "Vocabulary",
                "Dictionary",
                "Add names, jargon, or product terms to prefer",
            ],
            Self::Intelligence => &["Intelligence", "Summaries", "Reasoning effort"],
            Self::Advanced => &[
                "Advanced",
                "Local models",
                "Manage local models",
                "On-device models",
            ],
        }
    }
}

/// The AI tab holding a row one of `query`'s words names, so the settings search opens it.
pub fn ai_tab(query: &str, locale: &str) -> Option<AiTab> {
    AiTab::ALL.into_iter().find(|tab| {
        query
            .split_whitespace()
            .any(|word| matches_terms(tab.terms().iter(), word, locale))
    })
}

/// These open from General's About section, Account and billing or Integrations rather than the
/// settings sidebar; Cmd-K still lists them.
pub fn in_sidebar(page: Page) -> bool {
    !matches!(
        page.id,
        "changelog" | "referrals" | "insights" | "imports" | "crm" | "automations"
    )
}

/// Earlier labels of `page` and of pages merged into it, so Cmd-K still finds their new home.
pub fn former_labels(page: Page) -> &'static [&'static str] {
    match page.id {
        "app" => &["Appearance"],
        "account" => &["Billing"],
        "privacy" => &["Permissions"],
        "developers" => &["Developers"],
        "ai" => &["Transcription", "Intelligence", "Dictionary"],
        "team" => &["Teams"],
        _ => &[],
    }
}

/// Pages that open a workspace view instead of a settings page.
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
        "transcription" | "intelligence" | "dictionary" | "personalization" => "ai",
        "audio" => "meetings",
        "appearance" => "app",
        "stats" => "insights",
        "permissions" => "privacy",
        "billing" => "account",
        id => id,
    };
    PAGES
        .iter()
        .find(|page| page.id == id)
        .copied()
        .unwrap_or(PAGES[0])
}

/// Every whitespace-separated query term must appear in the English or localized
/// group, label, or search terms for `locale`.
pub fn matches(page: Page, query: &str, locale: &str) -> bool {
    matches_terms(
        [page.group, page.label].iter().chain(page.terms),
        query,
        locale,
    )
}

/// Whether `query` finds `page` and one of its words names a row the page keeps under
/// Advanced, so the group should open to show it.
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
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let locale = crate::i18n::resolve_display_locale(locale);
    let mut parts: Vec<&str> = Vec::with_capacity(entries.size_hint().0 * 2);
    for &entry in entries {
        parts.push(entry);
        let translated = crate::i18n::t_static(locale, entry);
        if translated != entry {
            parts.push(translated);
        }
    }
    let text = parts.join(" ").to_lowercase();
    query.split_whitespace().all(|term| text.contains(term))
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
            ("transcription", "ai"),
            ("intelligence", "ai"),
            ("dictionary", "ai"),
            ("personalization", "ai"),
            ("audio", "meetings"),
            ("appearance", "app"),
            ("stats", "insights"),
            ("permissions", "privacy"),
            ("billing", "account"),
        ] {
            assert_eq!(page(alias), page(canonical));
        }
        assert_eq!(page("unknown").id, "app");
    }

    #[test]
    fn search_finds_pages_by_the_controls_they_contain() {
        assert_eq!(found("dock"), ["app"]);
        assert_eq!(found(" 24-HOUR "), ["app"]);
        assert_eq!(found("api key"), ["ai", "developers"]);
        assert_eq!(found("dictionary"), ["ai"]);
        assert_eq!(found("teams"), ["team"]);
        assert_eq!(found("app lock"), ["privacy"]);
        assert_eq!(found("retention"), ["privacy"]);
        assert_eq!(found("microphone"), ["meetings", "dictation", "privacy"]);
        assert!(found("no such setting").is_empty());
        assert_eq!(found("").len(), PAGES.len());
    }

    #[test]
    fn search_naming_an_advanced_row_opens_advanced() {
        let general = page("app");
        assert!(opens_advanced(general, "week", crate::i18n::SOURCE_LOCALE));
        assert!(opens_advanced(
            general,
            "general week",
            crate::i18n::SOURCE_LOCALE
        ));
        assert!(opens_advanced(
            general,
            "data location",
            crate::i18n::SOURCE_LOCALE
        ));
        assert!(!opens_advanced(general, "tray", crate::i18n::SOURCE_LOCALE));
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
        assert_eq!(found_in("회의 시작", "ko"), ["meetings"]);
        assert_eq!(found_in("メイン言語", "ja"), ["app"]);
        assert!(found_in("기본 언어", "en").is_empty());
    }
}
