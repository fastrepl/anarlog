//! Language, timezone and week-start helpers matching `settings/general/{language,timezone,
//! week-start}.tsx`. Display names are the English `Intl.DisplayNames` output.

/// `CORE_TRANSCRIPTION_LANGUAGE_CODES` with their English names.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("ar", "Arabic"),
    ("be", "Belarusian"),
    ("bg", "Bulgarian"),
    ("bn", "Bangla"),
    ("bs", "Bosnian"),
    ("ca", "Catalan"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("de", "German"),
    ("el", "Greek"),
    ("en", "English"),
    ("es", "Spanish"),
    ("et", "Estonian"),
    ("fa", "Persian"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("he", "Hebrew"),
    ("hi", "Hindi"),
    ("hr", "Croatian"),
    ("hu", "Hungarian"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("kn", "Kannada"),
    ("ko", "Korean"),
    ("lt", "Lithuanian"),
    ("lv", "Latvian"),
    ("mk", "Macedonian"),
    ("mr", "Marathi"),
    ("ms", "Malay"),
    ("nl", "Dutch"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("sr", "Serbian"),
    ("sv", "Swedish"),
    ("ta", "Tamil"),
    ("te", "Telugu"),
    ("th", "Thai"),
    ("tl", "Filipino"),
    ("tr", "Turkish"),
    ("uk", "Ukrainian"),
    ("ur", "Urdu"),
    ("vi", "Vietnamese"),
    ("zh", "Chinese"),
];

/// `COMMON_TIMEZONES`: (IANA name, label, UTC offset detail).
pub const TIMEZONES: &[(&str, &str, &str)] = &[
    ("Pacific/Honolulu", "Hawaii", "UTC-10"),
    ("America/Anchorage", "Alaska", "UTC-9"),
    ("America/Los_Angeles", "Pacific Time", "UTC-8"),
    ("America/Denver", "Mountain Time", "UTC-7"),
    ("America/Chicago", "Central Time", "UTC-6"),
    ("America/New_York", "Eastern Time", "UTC-5"),
    ("America/Sao_Paulo", "Sao Paulo", "UTC-3"),
    ("Atlantic/Reykjavik", "Reykjavik", "UTC+0"),
    ("Europe/London", "London", "UTC+0/+1"),
    ("Europe/Paris", "Paris", "UTC+1/+2"),
    ("Europe/Berlin", "Berlin", "UTC+1/+2"),
    ("Africa/Cairo", "Cairo", "UTC+2"),
    ("Europe/Moscow", "Moscow", "UTC+3"),
    ("Asia/Dubai", "Dubai", "UTC+4"),
    ("Asia/Kolkata", "India", "UTC+5:30"),
    ("Asia/Bangkok", "Bangkok", "UTC+7"),
    ("Asia/Singapore", "Singapore", "UTC+8"),
    ("Asia/Shanghai", "China", "UTC+8"),
    ("Asia/Tokyo", "Tokyo", "UTC+9"),
    ("Asia/Seoul", "Seoul", "UTC+9"),
    ("Australia/Sydney", "Sydney", "UTC+10/+11"),
    ("Pacific/Auckland", "Auckland", "UTC+12/+13"),
];

/// The ISO 639 base of a locale tag (`en-US` → `en`), using the transcription aliases.
pub fn base_code(code: &str) -> String {
    let language = code
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !(2..=3).contains(&language.len()) || !language.chars().all(|c| c.is_ascii_lowercase()) {
        return String::new();
    }
    match language.as_str() {
        "fil" => "tl".into(),
        "bho" => "bh".into(),
        "iw" => "he".into(),
        "in" => "id".into(),
        _ => language,
    }
}

pub fn language_name(code: &str) -> String {
    let base = base_code(code);
    LANGUAGES
        .iter()
        .find(|(language, _)| *language == base)
        .map(|(_, name)| (*name).to_owned())
        .unwrap_or_else(|| code.to_owned())
}

/// `getAdditionalSpokenLanguages`: base codes, without the main language or duplicates.
pub fn additional_spoken(main: &str, stored: &str) -> Vec<String> {
    let main = base_code(main);
    let mut languages = Vec::new();
    for code in serde_json::from_str::<Vec<String>>(stored).unwrap_or_default() {
        let code = base_code(&code);
        if !code.is_empty() && code != main && !languages.contains(&code) {
            languages.push(code);
        }
    }
    languages
}

/// Languages offered while typing in the spoken-language field: names containing `query`,
/// without the main language or ones already chosen.
pub fn spoken_matches(
    query: &str,
    main: &str,
    selected: &[String],
    display_locale: &str,
) -> Vec<&'static str> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let main = base_code(main);
    LANGUAGES
        .iter()
        .filter(|(code, name)| {
            *code != main
                && !selected.iter().any(|chosen| chosen == code)
                && (name.to_lowercase().contains(&query)
                    || crate::i18n::t_static(display_locale, name)
                        .to_lowercase()
                        .contains(&query))
        })
        .map(|(code, _)| *code)
        .collect()
}

/// The IANA zone the OS uses, read from the `/etc/localtime` link on macOS and Linux.
pub fn system_timezone() -> String {
    if let Ok(zone) = std::env::var("TZ")
        && zone.contains('/')
    {
        return zone.trim_start_matches(':').to_owned();
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|path| {
            let path = path.to_string_lossy().into_owned();
            path.split_once("zoneinfo/")
                .map(|(_, zone)| zone.to_owned())
        })
        .unwrap_or_default()
}

/// Regions whose calendar weeks do not start on Monday (CLDR `firstDay` sun, sat or fri),
/// matching `apps/desktop/src/settings/general/week-start.tsx` and `workspace/calendar.rs`.
pub fn week_start_for_locale(locale: Option<&str>) -> &'static str {
    const NON_MONDAY: &[&str] = &[
        "AE", "AF", "AG", "AS", "BD", "BH", "BR", "BS", "BT", "BW", "BZ", "CA", "CN", "CO", "DJ",
        "DM", "DO", "DZ", "EG", "ET", "GT", "GU", "HK", "HN", "ID", "IL", "IN", "IQ", "IR", "JM",
        "JO", "JP", "KE", "KH", "KR", "KW", "LA", "LY", "MH", "MM", "MO", "MT", "MV", "MX", "MZ",
        "NI", "NP", "OM", "PA", "PE", "PH", "PK", "PR", "PT", "PY", "QA", "SA", "SD", "SG", "SV",
        "SY", "TH", "TT", "TW", "UM", "US", "VE", "VI", "WS", "YE", "ZA", "ZW",
    ];
    match locale.and_then(locale_region) {
        Some(region)
            if !NON_MONDAY
                .iter()
                .any(|other| other.eq_ignore_ascii_case(region)) =>
        {
            "monday"
        }
        _ => "sunday",
    }
}

/// The two-letter region of a BCP 47 or POSIX locale: `GB` in `en-GB`, `de_DE.UTF-8@euro` gives
/// `DE` and `zh-Hant-TW` gives `TW`.
pub fn locale_region(locale: &str) -> Option<&str> {
    locale
        .split(['.', '@'])
        .next()
        .unwrap_or_default()
        .split(['_', '-'])
        .skip(1)
        .find(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

fn resolve_time_locale(
    prefer_posix_env: bool,
    env_var: impl Fn(&str) -> Option<String>,
    sys_locale: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let posix_env = || {
        ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .find_map(|name| env_var(name).filter(|value| !value.is_empty()))
    };
    if prefer_posix_env {
        posix_env().or_else(sys_locale)
    } else {
        sys_locale().or_else(posix_env)
    }
}

/// Resolves the OS locale for week-start defaults.
///
/// On non-macOS Unix (e.g. Linux), `sys_locale::get_locale()` reads message-locale variables
/// (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG`) and ignores `LC_TIME`, so POSIX time-format
/// precedence (`LC_ALL`, `LC_TIME`, `LANG`) runs first. On macOS and Windows, `sys_locale`
/// takes precedence with POSIX env fallback.
pub fn system_time_locale() -> Option<String> {
    resolve_time_locale(
        cfg!(all(unix, not(target_os = "macos"))),
        |name| std::env::var(name).ok(),
        sys_locale::get_locale,
    )
}

/// Regions whose calendar weeks start on Sunday (CLDR `firstDay`), resolved from
/// [`system_time_locale`].
pub fn system_week_start() -> &'static str {
    week_start_for_locale(system_time_locale().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additional_languages_drop_the_main_language_and_duplicates() {
        assert_eq!(
            additional_spoken("en-US", r#"["en","ko-KR","ko","fil","bad tag"]"#),
            ["ko", "tl"]
        );
        assert!(additional_spoken("en", "not json").is_empty());
        assert_eq!(spoken_matches(" KOR ", "en-US", &[], "ru"), ["ko"]);
        assert!(spoken_matches("корей", "en", &["ko".into()], "ru").is_empty());
        assert!(spoken_matches("eng", "en-US", &[], "en").is_empty());
        assert!(spoken_matches("  ", "en", &[], "en").is_empty());
        assert_eq!(spoken_matches(" КОРЕЙ ", "en", &[], "ru"), ["ko"]);
        assert_eq!(language_name("ko-KR"), "Korean");
        assert_eq!(language_name("xx"), "xx");
    }

    #[test]
    fn week_start_resolves_sunday_and_monday_regions_including_script_subtags() {
        for tag in [
            Some("en-US"),
            Some("ko-KR"),
            Some("ja-JP"),
            Some("zh-Hans-CN"),
            Some("zh-Hant-TW"),
            Some("en_US.UTF-8"),
            Some("C"),
            Some(""),
            None,
        ] {
            assert_eq!(week_start_for_locale(tag), "sunday", "{tag:?}");
        }
        for tag in [
            Some("en-GB"),
            Some("de-DE"),
            Some("de_DE.UTF-8@euro"),
            Some("fr-FR"),
            Some("sr-Latn-RS"),
            Some("sv-se"),
        ] {
            assert_eq!(week_start_for_locale(tag), "monday", "{tag:?}");
        }
        assert!(matches!(system_week_start(), "sunday" | "monday"));
    }

    #[test]
    fn linux_time_locale_prefers_lc_time_over_lang_and_sys_locale() {
        let env = |name: &str| match name {
            "LC_TIME" => Some("de_DE.UTF-8".to_owned()),
            "LANG" => Some("en_US.UTF-8".to_owned()),
            _ => None,
        };
        let linux_locale = resolve_time_locale(true, env, || Some("en-US".to_owned()));
        assert_eq!(linux_locale.as_deref(), Some("de_DE.UTF-8"));
        assert_eq!(week_start_for_locale(linux_locale.as_deref()), "monday");
        assert_eq!(
            crate::workspace::calendar::week_start("", linux_locale.as_deref()),
            1
        );

        // LC_ALL overrides LC_TIME on POSIX.
        let lc_all_env = |name: &str| match name {
            "LC_ALL" => Some("en_US.UTF-8".to_owned()),
            "LC_TIME" => Some("de_DE.UTF-8".to_owned()),
            _ => None,
        };
        let lc_all_locale = resolve_time_locale(true, lc_all_env, || Some("de-DE".to_owned()));
        assert_eq!(week_start_for_locale(lc_all_locale.as_deref()), "sunday");

        // When POSIX env vars are unset, fall back to sys_locale.
        let fallback_locale = resolve_time_locale(true, |_| None, || Some("fr-FR".to_owned()));
        assert_eq!(week_start_for_locale(fallback_locale.as_deref()), "monday");

        // On macOS/Windows, the OS regional-format locale wins over env vars.
        let os_locale = resolve_time_locale(false, env, || Some("en-US".to_owned()));
        assert_eq!(os_locale.as_deref(), Some("en-US"));
        assert_eq!(week_start_for_locale(os_locale.as_deref()), "sunday");
    }
}
