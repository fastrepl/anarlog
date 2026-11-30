use std::hash::{DefaultHasher, Hash, Hasher};
use sysinfo::System;

pub fn cpu_arch() -> String {
    System::cpu_arch()
}

pub fn os_version() -> String {
    normalize_os_version(System::os_version().as_deref())
}

pub fn long_os_version() -> String {
    System::long_os_version().unwrap_or("Unknown".to_string())
}

fn normalize_os_version(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "unknown".to_string();
    };
    let normalized = raw
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(".");
    if normalized.is_empty() {
        "unknown".to_string()
    } else {
        normalized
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
        assert_eq!(normalize_os_version(Some("15.4.1")), "15.4.1");
        assert_eq!(normalize_os_version(Some("11 (26100)")), "11.26100");
        assert_eq!(normalize_os_version(Some("24.04")), "24.04");
        assert_eq!(normalize_os_version(None), "unknown");
        assert!(!os_version().contains(char::is_whitespace));
    }
}
