use std::sync::Arc;

use desktop_runtime::{Result, RuntimeHandle, ServiceError};
use serde_json::{Value, json};

const COUNTRIES: &[&str] = &[
    "AT", "AX", "BE", "BG", "CH", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GB", "GF", "GP",
    "GR", "HR", "HU", "IE", "IS", "IT", "LI", "LT", "LU", "LV", "MF", "MQ", "MT", "NL", "NO", "PL",
    "PT", "RE", "RO", "SE", "SI", "SK", "YT",
];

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

pub fn in_eu(ip_country: Option<&str>, locale: Option<&str>, timezone: &str) -> bool {
    ip_country.is_some_and(is_eu_country)
        || locale
            .and_then(super::locale::locale_region)
            .is_some_and(is_eu_country)
        || ZONES.contains(&timezone)
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingRegion {
    Pending,
    Us,
    Device,
    OwnProvider,
}

impl ProcessingRegion {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Us => "us",
            Self::Device => "device",
            Self::OwnProvider => "own_provider",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Pending, Self::Us, Self::Device, Self::OwnProvider]
            .into_iter()
            .find(|region| region.as_str() == value)
    }
}

pub const DEVICE_AVAILABLE: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub account: Arc<str>,
    pub device: bool,
}

#[derive(Clone, Default)]
pub struct Ask(pub Option<Question>);

impl gpui::Global for Ask {}

#[derive(Clone, Copy, Default)]
pub struct SignedInFromEu(pub bool);

impl gpui::Global for SignedInFromEu {}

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
                .map_err(failure)?;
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
            let _ = runtime.shutdown().await;
        });
    }
}
