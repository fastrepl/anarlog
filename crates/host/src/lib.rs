use std::hash::{DefaultHasher, Hash, Hasher};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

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
}
