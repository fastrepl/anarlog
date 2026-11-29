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
pub fn spoken_matches(query: &str, main: &str, selected: &[String]) -> Vec<&'static str> {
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
                && name.to_lowercase().contains(&query)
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
    let region = locale
        .map(|tag| tag.split(['.', '@']).next().unwrap_or_default())
        .and_then(|tag| {
            tag.split(['_', '-'])
                .skip(1)
                .find(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_alphabetic()))
        });
    match region {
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

/// Regions whose calendar weeks start on Sunday (CLDR `firstDay`), from the OS locale via
/// `sys_locale` with a POSIX environment fallback.
pub fn system_week_start() -> &'static str {
    let locale = sys_locale::get_locale().or_else(|| {
        ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    });
    week_start_for_locale(locale.as_deref())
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
        assert_eq!(spoken_matches(" KOR ", "en-US", &[]), ["ko"]);
        assert!(spoken_matches("kor", "en", &["ko".into()]).is_empty());
        assert!(spoken_matches("eng", "en-US", &[]).is_empty());
        assert!(spoken_matches("  ", "en", &[]).is_empty());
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
}
