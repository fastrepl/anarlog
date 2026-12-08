use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

static USAGE_DATA_SHARED: AtomicBool = AtomicBool::new(false);
static FIRST_PARTY_API: RwLock<Option<url::Origin>> = RwLock::new(None);

pub fn cpu_arch() -> String {
    System::cpu_arch()
}

pub fn os_version() -> String {
    let distro = cfg!(target_os = "linux").then(System::distribution_id);
    format_os_version(distro.as_deref(), System::os_version().as_deref())
}

pub fn long_os_version() -> String {
    System::long_os_version().unwrap_or("Unknown".to_string())
}

/// The first CPU's marketing name, such as `Apple M2 Pro`; empty when the OS doesn't report one.
pub fn cpu_brand() -> String {
    let system =
        System::new_with_specifics(RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing()));
    system
        .cpus()
        .first()
        .map(|cpu| cpu.brand().trim().to_owned())
        .unwrap_or_default()
}

/// Installed physical memory in bytes; 0 when the OS doesn't report it.
pub fn total_memory_bytes() -> u64 {
    System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
    )
    .total_memory()
}

fn normalize_os_token(raw: Option<&str>) -> Option<String> {
    let raw = raw.map(str::trim).filter(|value| !value.is_empty())?;
    let normalized = raw
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(".");
    (!normalized.is_empty()).then_some(normalized)
}

fn format_os_version(distro: Option<&str>, version: Option<&str>) -> String {
    let distro = normalize_os_token(distro)
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| !matches!(value.as_str(), "linux" | "unknown"));
    let version = normalize_os_token(version);
    match (distro, version) {
        (Some(distro), Some(version)) => format!("{distro}-{version}"),
        (Some(distro), None) => distro,
        (None, Some(version)) => version,
        (None, None) => "unknown".to_string(),
    }
}

pub fn fingerprint() -> String {
    fingerprint_from(&machine_uid::get().unwrap_or_default())
}

/// The fingerprint of a machine UID: unpadded hex of its `DefaultHasher` hash.
pub fn fingerprint_from(machine_uid: &str) -> String {
    let mut hasher = DefaultHasher::new();
    machine_uid.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// Records whether the user shares usage data. Until the app sets it, usage data counts as not
/// shared, so requests made before consent loads still opt out.
pub fn set_usage_data_shared(shared: bool) {
    USAGE_DATA_SHARED.store(shared, Ordering::SeqCst);
}

/// The header that asks Anarlog's API to record no analytics for a request, present while usage
/// data is not shared. Send it only to Anarlog's own API and proxies.
pub fn usage_data_header() -> Option<(&'static str, &'static str)> {
    (!USAGE_DATA_SHARED.load(Ordering::SeqCst)).then_some(("x-anarlog-usage-data", "off"))
}

/// Records the Anarlog API the app is configured to use, the only origin
/// [`usage_data_headers`] sends the header to.
pub fn set_first_party_api(api: &str) {
    let origin = url::Url::parse(api).ok().map(|url| url.origin());
    *FIRST_PARTY_API
        .write()
        .unwrap_or_else(PoisonError::into_inner) = origin;
}

/// The usage-data header for one outbound request, read when it is sent. `None` unless
/// `destination` has the configured API's scheme, host and port (a WebSocket handshake counts as a
/// request to the matching HTTP(S) origin); then the header while usage data is not shared.
pub fn usage_data_headers(destination: &url::Url) -> Option<Vec<(String, String)>> {
    let first_party = FIRST_PARTY_API
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if first_party.as_ref() != Some(&http_origin(destination)) {
        return None;
    }
    Some(
        usage_data_header()
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    )
}

fn http_origin(url: &url::Url) -> url::Origin {
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return url.origin(),
    };
    let mut url = url.clone();
    let _ = url.set_scheme(scheme);
    url.origin()
}

pub enum ProcessMatcher {
    Name(String),
    Sidecar,
}

pub fn kill_processes_by_matcher(matcher: ProcessMatcher) -> u16 {
    let targets = match matcher {
        ProcessMatcher::Name(name) => vec![name],
        ProcessMatcher::Sidecar => vec![
            "anarlog-sidecar".to_string(),
            "char-sidecar".to_string(),
            "hyprnote-sidecar".to_string(),
        ],
    };

    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

    let mut killed_count = 0;

    for process in sys.processes().values() {
        let process_name = process.name().to_string_lossy();

        if targets.iter().any(|t| process_name.contains(t)) && process.kill() {
            killed_count += 1;
        }
    }

    killed_count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable() {
        let a = fingerprint();
        let b = fingerprint();
        assert_eq!(a, b);
        assert!(!a.is_empty());
    }

    #[test]
    fn os_version_normalizes_platform_strings_without_spaces() {
        assert_eq!(format_os_version(None, Some("15.4.1")), "15.4.1");
        assert_eq!(format_os_version(None, Some("11 (26100)")), "11.26100");
        assert_eq!(
            format_os_version(Some("ubuntu"), Some("24.04")),
            "ubuntu-24.04"
        );
        assert_eq!(format_os_version(Some("arch"), None), "arch");
        assert_eq!(format_os_version(None, None), "unknown");
        assert!(!os_version().contains(char::is_whitespace));
    }

    #[test]
    fn usage_data_header_reaches_only_the_configured_api_origin() {
        let headers = |destination: &str| usage_data_headers(&destination.parse().unwrap());
        let off = Some(vec![(
            "x-anarlog-usage-data".to_string(),
            "off".to_string(),
        )]);
        set_first_party_api("https://api.anarlog.so");
        set_usage_data_shared(false);

        assert_eq!(headers("https://api.anarlog.so/stt/listen"), off);
        assert_eq!(headers("wss://api.anarlog.so:443/listen?provider=x"), off);
        assert_eq!(headers("http://127.0.0.1:50060/stt/listen"), None);
        assert_eq!(
            headers("https://storage.example.com/upload?signature=x"),
            None
        );
        assert_eq!(headers("ws://api.anarlog.so/listen"), None);
        assert_eq!(headers("https://api.anarlog.so:8443/stt"), None);

        set_usage_data_shared(true);
        assert_eq!(
            headers("https://api.anarlog.so/stt/listen"),
            Some(Vec::new())
        );
    }
}
