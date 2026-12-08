//! FAS-78: becoming paid no longer switches an EU account's transcription and summaries to
//! Anarlog Cloud (US) on its own. The account's region is worked out once and pinned per
//! account on this device: EU when the sign-in page's IP country, this computer's regional
//! format or its timezone says so, without ever asking for location. An EU account then picks
//! where its meetings are processed before anything switches.

use std::sync::Arc;

use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use serde_json::{Value, json};

/// EU-27 (with Åland and the outermost regions, which have their own ISO codes), the EEA,
/// Switzerland and the UK.
const COUNTRIES: &[&str] = &[
    "AT", "AX", "BE", "BG", "CH", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GB", "GF", "GP",
    "GR", "HR", "HU", "IE", "IS", "IT", "LI", "LT", "LU", "LV", "MF", "MQ", "MT", "NL", "NO", "PL",
    "PT", "RE", "RO", "SE", "SI", "SK", "YT",
];

/// The `zone.tab` zones of [`COUNTRIES`].
const ZONES: &[&str] = &[
    "Africa/Ceuta",
    "America/Cayenne",
    "America/Guadeloupe",
    "America/Marigot",
    "America/Martinique",
    "Asia/Famagusta",
    "Asia/Nicosia",
    "Atlantic/Azores",
    "Atlantic/Canary",
    "Atlantic/Madeira",
    "Atlantic/Reykjavik",
    "Europe/Amsterdam",
    "Europe/Athens",
    "Europe/Berlin",
    "Europe/Bratislava",
    "Europe/Brussels",
    "Europe/Bucharest",
    "Europe/Budapest",
    "Europe/Busingen",
    "Europe/Copenhagen",
    "Europe/Dublin",
    "Europe/Helsinki",
    "Europe/Lisbon",
    "Europe/Ljubljana",
    "Europe/London",
    "Europe/Luxembourg",
    "Europe/Madrid",
    "Europe/Malta",
    "Europe/Mariehamn",
    "Europe/Oslo",
    "Europe/Paris",
    "Europe/Prague",
    "Europe/Riga",
    "Europe/Rome",
    "Europe/Sofia",
    "Europe/Stockholm",
    "Europe/Tallinn",
    "Europe/Vaduz",
    "Europe/Vienna",
    "Europe/Vilnius",
    "Europe/Warsaw",
    "Europe/Zagreb",
    "Europe/Zurich",
    "Indian/Mayotte",
    "Indian/Reunion",
];

pub fn is_eu_country(code: &str) -> bool {
    COUNTRIES
        .iter()
        .any(|country| country.eq_ignore_ascii_case(code))
}

/// EU when any signal says so: placing an EU user in the US is the costly mistake, while a
/// non-EU user placed in the EU only answers one question.
pub fn in_eu(ip_country: Option<&str>, locale: Option<&str>, timezone: &str) -> bool {
    ip_country.is_some_and(is_eu_country)
        || locale
            .and_then(super::locale::locale_region)
            .is_some_and(is_eu_country)
        || ZONES.contains(&timezone)
}

/// This computer's regional format and timezone, read from settings the OS already exposes.
pub fn os_in_eu() -> bool {
    #[cfg(target_os = "windows")]
    if windows_zone_in_eu() {
        return true;
    }
    in_eu(
        None,
        super::locale::system_time_locale().as_deref(),
        &super::locale::system_timezone(),
    )
}

/// The Windows zones (CLDR `windowsZones`) of [`COUNTRIES`] in Europe, where Windows does not
/// report an IANA zone. Zones that mostly cover other continents are left to the other signals.
#[cfg(target_os = "windows")]
const WINDOWS_ZONES: &[&str] = &[
    "Azores Standard Time",
    "Central Europe Standard Time",
    "Central European Standard Time",
    "FLE Standard Time",
    "GMT Standard Time",
    "GTB Standard Time",
    "Romance Standard Time",
    "W. Europe Standard Time",
];

#[cfg(target_os = "windows")]
fn windows_zone_in_eu() -> bool {
    windows_registry::LOCAL_MACHINE
        .open(r"SYSTEM\CurrentControlSet\Control\TimeZoneInformation")
        .and_then(|key| key.get_string("TimeZoneKeyName"))
        .is_ok_and(|zone| WINDOWS_ZONES.contains(&zone.trim_end_matches('\0')))
}

/// Where a paid account's meetings are processed when it has no provider of its own, stored
/// per account in `app_settings` as `processing_region:<account id>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingRegion {
    /// An EU account that has not chosen yet: nothing switches to Anarlog Cloud.
    Pending,
    /// Anarlog Cloud (US). Accounts outside the EU get it without being asked.
    Us,
    /// Anarlog Cloud (EU): hosted transcription and summaries go to Anarlog's EU deployment.
    Eu,
    /// Transcription and summaries on this computer.
    Device,
    /// A provider the user sets up in Settings.
    OwnProvider,
}

impl ProcessingRegion {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Us => "us",
            Self::Eu => "eu",
            Self::Device => "device",
            Self::OwnProvider => "own_provider",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [
            Self::Pending,
            Self::Us,
            Self::Eu,
            Self::Device,
            Self::OwnProvider,
        ]
        .into_iter()
        .find(|region| region.as_str() == value)
    }
}

/// Whether this computer can run transcription and summaries itself: on-device models need
/// Apple Silicon.
pub const DEVICE_AVAILABLE: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// An account waiting for its processing choice. `device` offers this computer as the second
/// choice; without it, the second choice is the user's own provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub account: Arc<str>,
    pub device: bool,
}

#[derive(Clone, Default)]
pub struct Ask(pub Option<Question>);

impl gpui::Global for Ask {}

/// Whether a sign-in in this session came from an EU IP country. It is set before that sign-in
/// completes, so a plan that loads first cannot pin Anarlog Cloud (US) for the account. Nothing
/// clears it, so a rejected or later callback cannot undo it; leaning EU only asks once more.
#[derive(Clone, Copy, Default)]
pub struct SignedInFromEu(pub bool);

impl gpui::Global for SignedInFromEu {}

/// The sign-in page's IP country, carried on the desktop auth link.
pub fn sign_in_country(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == "country")
        .map(|(_, value)| value.into_owned())
}

fn key(account: &str) -> String {
    format!("processing_region:{account}")
}

fn failure(error: impl ToString) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

/// The account's stored region, storing `default` first when it has none, so a later sign-in
/// from somewhere else never moves it. `None` is a value this build does not know, such as a
/// region a newer build added; it never switches anything.
pub async fn pin(
    runtime: &RuntimeHandle,
    account: &str,
    default: ProcessingRegion,
) -> Result<Option<ProcessingRegion>> {
    let key = key(account);
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json) VALUES (?1, ?2) ON CONFLICT(id) DO NOTHING".into(),
                    vec![json!(key), json!(json!(default.as_str()).to_string())],
                )
                .await
                .map(|_| ())
                .map_err(failure)
        })?
        .receive()
        .await?;
    stored(runtime, account).await
}

/// The account's stored region, without pinning one. `None` also covers a region this build
/// does not know.
pub async fn stored(runtime: &RuntimeHandle, account: &str) -> Result<Option<ProcessingRegion>> {
    let key = key(account);
    runtime
        .submit(move |services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id=?1".into(),
                    vec![json!(key)],
                )
                .await
                .map_err(failure)?;
            Ok(rows
                .first()
                .and_then(|row| row["value_json"].as_str())
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|value| value.as_str().and_then(ProcessingRegion::parse)))
        })?
        .receive()
        .await
}

/// Pins the EU region for an account whose sign-in page saw an EU IP country. Any other country
/// decides nothing on its own: the OS signals still count when the account turns paid.
pub async fn pin_sign_in(
    runtime: &RuntimeHandle,
    account: &str,
    ip_country: Option<&str>,
) -> Result<()> {
    if ip_country.is_some_and(is_eu_country) {
        pin(runtime, account, ProcessingRegion::Pending).await?;
    }
    Ok(())
}

/// Saves the user's answer.
pub async fn choose(
    runtime: &RuntimeHandle,
    account: &str,
    region: ProcessingRegion,
) -> Result<()> {
    let key = key(account);
    runtime
        .submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
                    vec![json!(key), json!(json!(region.as_str()).to_string())],
                )
                .await
                .map(|_| ())
                .map_err(failure)
        })?
        .receive()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_eu_signal_makes_the_region_eu() {
        assert!(in_eu(Some("DE"), Some("en-US"), "America/New_York"));
        assert!(in_eu(Some("gb"), None, ""));
        assert!(in_eu(None, Some("fr_CH.UTF-8"), "Asia/Seoul"));
        assert!(in_eu(Some("US"), Some("en-US"), "Europe/Berlin"));
        assert!(in_eu(Some("KR"), Some("nb-NO"), "Asia/Seoul"));
        assert!(in_eu(None, None, "Atlantic/Canary"));
        assert!(!in_eu(Some("US"), Some("en-US"), "America/Los_Angeles"));
        assert!(!in_eu(None, Some("tr-TR"), "Europe/Istanbul"));
        assert!(!in_eu(None, Some("uk-UA"), "Europe/Kyiv"));
        assert!(!in_eu(None, Some("de"), "Etc/UTC"));
        assert!(!in_eu(None, None, ""));
    }

    #[test]
    fn a_pinned_region_survives_later_signals_and_only_an_answer_changes_it() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(async {
            ready.receive().await.unwrap();
            pin_sign_in(&runtime, "traveler", Some("US")).await.unwrap();
            assert_eq!(
                pin(&runtime, "traveler", ProcessingRegion::Us)
                    .await
                    .unwrap(),
                Some(ProcessingRegion::Us)
            );
            pin_sign_in(&runtime, "traveler", Some("DE")).await.unwrap();
            assert_eq!(
                pin(&runtime, "traveler", ProcessingRegion::Pending)
                    .await
                    .unwrap(),
                Some(ProcessingRegion::Us)
            );

            pin_sign_in(&runtime, "berlin", Some("DE")).await.unwrap();
            assert_eq!(
                pin(&runtime, "berlin", ProcessingRegion::Us).await.unwrap(),
                Some(ProcessingRegion::Pending)
            );
            choose(&runtime, "berlin", ProcessingRegion::Device)
                .await
                .unwrap();
            assert_eq!(
                pin(&runtime, "berlin", ProcessingRegion::Us).await.unwrap(),
                Some(ProcessingRegion::Device)
            );
            choose(&runtime, "berlin", ProcessingRegion::Eu)
                .await
                .unwrap();
            assert_eq!(
                stored(&runtime, "berlin").await.unwrap(),
                Some(ProcessingRegion::Eu)
            );
            assert_eq!(stored(&runtime, "nobody").await.unwrap(), None);
            let _ = runtime.shutdown().await;
        });
    }
}
