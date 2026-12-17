use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use anlg_bundle::{is_app_bundle, read_bundle_info};
use cidre::core_audio as ca;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::NSString;
use sysinfo::{Pid, System};

use super::InstalledApp;

const APPLE_CALL_DAEMON_IDS: &[&str] = &[
    "/usr/libexec/avconferenced",
    "com.apple.avconferenced",
    "com.apple.TelephonyUtilities",
    "com.apple.TelephonyUtilities.callservicesd",
];

#[cfg(target_os = "macos")]
struct MicProcessSnapshot {
    pid: Option<i32>,
    is_running_input: Result<bool, crate::Error>,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct FallbackAppMetadata {
    bundle_id: Option<String>,
    name: Option<String>,
    executable_path: Option<String>,
    executable_name: Option<String>,
}

#[cfg(target_os = "macos")]
pub fn list_installed_apps() -> Vec<InstalledApp> {
    let app_dirs = [
        "/Applications".to_string(),
        format!("{}/Applications", std::env::var("HOME").unwrap_or_default()),
    ];

    let mut apps = Vec::new();

    for dir in app_dirs {
        let path = PathBuf::from(dir);
        if !path.exists() {
            continue;
        }

        let mut stack = vec![path];
        while let Some(current) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };

            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }

                if is_app_bundle(&path) {
                    if let Some(info) = read_bundle_info(&path) {
                        apps.push(InstalledApp {
                            id: info.id,
                            name: info.name,
                        });
                    }
                } else {
                    stack.push(path);
                }
            }
        }
    }

    apps.sort_by(|a, b| a.name.cmp(&b.name));
    apps
}

#[cfg(not(target_os = "macos"))]
pub fn list_installed_apps() -> Vec<InstalledApp> {
    Vec::new()
}

#[cfg(target_os = "macos")]
pub fn list_mic_using_apps() -> Result<Vec<InstalledApp>, crate::Error> {
    let processes =
        ca::System::processes().map_err(|e| crate::Error::AudioProcessQuery(format!("{e:?}")))?;

    let snapshots = processes.into_iter().map(|process| {
        let pid = process.pid().ok();
        let is_running_input = process.is_running_input().map_err(|e| {
            crate::Error::AudioProcessState(match pid {
                Some(pid) => format!("pid {pid}: {e:?}"),
                None => format!("unknown pid: {e:?}"),
            })
        });

        MicProcessSnapshot {
            pid,
            is_running_input,
        }
    });

    let mut apps = build_mic_using_apps(snapshots, resolve_to_app, fallback_app_for_pid)?;
    label_apple_call_daemon(&mut apps, detected_apple_call_app_name());
    Ok(apps)
}

fn detected_apple_call_app_name() -> Option<&'static str> {
    let face_time = apple_call_app_state("com.apple.FaceTime");
    let phone = apple_call_app_state("com.apple.mobilephone");

    select_apple_call_app_name(face_time.0, face_time.1, phone.0, phone.1)
}

fn apple_call_app_state(bundle_id: &str) -> (bool, bool) {
    let bundle_id = NSString::from_str(bundle_id);
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id);
    (!apps.is_empty(), apps.iter().any(|app| app.isActive()))
}

fn select_apple_call_app_name(
    face_time_running: bool,
    face_time_active: bool,
    phone_running: bool,
    phone_active: bool,
) -> Option<&'static str> {
    if face_time_active {
        return Some("FaceTime");
    }
    if phone_active {
        return Some("iPhone Call");
    }

    match (face_time_running, phone_running) {
        (true, false) => Some("FaceTime"),
        (false, true) => Some("iPhone Call"),
        _ => None,
    }
}

fn label_apple_call_daemon(apps: &mut [InstalledApp], running_app_name: Option<&str>) {
    let Some(running_app_name) = running_app_name else {
        return;
    };

    for app in apps {
        if APPLE_CALL_DAEMON_IDS.contains(&app.id.as_str()) {
            app.name = running_app_name.to_string();
        }
    }
}

fn add_process_app(apps: &mut Vec<InstalledApp>, mut app: InstalledApp) {
    let id = super::mic_app_id(&app.id);
    if apps.iter().any(|known| known.id == id) {
        return;
    }
    if id != app.id {
        app.id = id.to_owned();
        app.name = "Microsoft Teams".into();
    }
    apps.push(app);
}

pub(super) fn apps_holding_power_assertion(name: &str) -> Result<Vec<InstalledApp>, crate::Error> {
    let mut apps = Vec::new();
    for pid in power_assertion_pids(name)? {
        let app = resolve_to_app(pid).unwrap_or_else(|| fallback_app_for_pid(pid));
        add_process_app(&mut apps, app);
    }
    Ok(apps)
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C-unwind" {
    fn IOPMCopyAssertionsByProcess(assertions_by_pid: *mut *const CFDictionary) -> i32;
}

fn power_assertion_pids(name: &str) -> Result<Vec<i32>, crate::Error> {
    let mut raw: *const CFDictionary = std::ptr::null();
    let status = unsafe { IOPMCopyAssertionsByProcess(&mut raw) };
    if status != 0 {
        return Err(crate::Error::PowerAssertionQuery(format!(
            "IOPMCopyAssertionsByProcess returned {status:#x}"
        )));
    }
    let Some(raw) = NonNull::new(raw.cast_mut()) else {
        return Ok(Vec::new());
    };
    let by_pid = unsafe {
        CFRetained::cast_unchecked::<CFDictionary<CFType, CFType>>(CFRetained::from_raw(raw))
    };
    let name_key = CFString::from_static_str("AssertName");
    let (pids, assertions) = by_pid.to_vecs();
    let mut holders = Vec::new();
    for (pid, assertions) in pids.iter().zip(assertions) {
        let Some(pid) = pid.downcast_ref::<CFNumber>().and_then(CFNumber::as_i32) else {
            continue;
        };
        let Ok(assertions) = assertions.downcast::<CFArray>() else {
            continue;
        };
        let assertions = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(assertions) };
        let named = assertions.iter().any(|assertion| {
            let Ok(assertion) = assertion.downcast::<CFDictionary>() else {
                return false;
            };
            let assertion =
                unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(assertion) };
            assertion
                .get(&name_key)
                .and_then(|value| value.downcast::<CFString>().ok())
                .is_some_and(|value| value.to_string().contains(name))
        });
        if named && !holders.contains(&pid) {
            holders.push(pid);
        }
    }
    Ok(holders)
}

fn resolve_to_app(pid: i32) -> Option<InstalledApp> {
    resolve_via_nsrunningapp(pid).or_else(|| resolve_via_sysinfo(pid))
}

fn build_mic_using_apps<I, F, G>(
    processes: I,
    mut resolve_to_app: F,
    mut fallback_app_for_pid: G,
) -> Result<Vec<InstalledApp>, crate::Error>
where
    I: IntoIterator<Item = MicProcessSnapshot>,
    F: FnMut(i32) -> Option<InstalledApp>,
    G: FnMut(i32) -> InstalledApp,
{
    let mut apps = Vec::new();

    for process in processes {
        if !process.is_running_input? {
            continue;
        }

        let pid = process.pid.ok_or_else(|| {
            crate::Error::AudioProcessState("running input process missing pid".to_string())
        })?;

        let app = resolve_to_app(pid).unwrap_or_else(|| fallback_app_for_pid(pid));
        add_process_app(&mut apps, app);
    }

    Ok(apps)
}

fn resolve_via_nsrunningapp(pid: i32) -> Option<InstalledApp> {
    std::panic::catch_unwind(|| resolve_via_nsrunningapp_inner(pid))
        .ok()
        .flatten()
}

fn resolve_via_nsrunningapp_inner(pid: i32) -> Option<InstalledApp> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;

    if let Some(bundle_url) = app.bundleURL()
        && let Some(path_ns) = bundle_url.path()
    {
        let path_str = path_ns.to_string();
        if let Some(resolved) = find_outermost_app(Path::new(&path_str)) {
            return Some(resolved);
        }
    }

    let bundle_id = app.bundleIdentifier()?.to_string();
    let name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_else(|| bundle_id.clone());

    Some(InstalledApp {
        id: bundle_id,
        name,
    })
}

fn resolve_via_sysinfo(pid: i32) -> Option<InstalledApp> {
    let mut sys = System::new();
    let pid = Pid::from_u32(pid as u32);
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);

    let exe_path = sys.process(pid)?.exe()?;
    find_outermost_app(exe_path)
}

fn fallback_app_for_pid(pid: i32) -> InstalledApp {
    let mut metadata = FallbackAppMetadata::default();

    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        metadata.bundle_id = app.bundleIdentifier().map(|id| id.to_string());
        metadata.name = app.localizedName().map(|name| name.to_string());
    }

    let mut sys = System::new();
    let pid_ref = Pid::from_u32(pid as u32);
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid_ref]), true);

    if let Some(process) = sys.process(pid_ref) {
        metadata.executable_path = process.exe().map(|path| path.to_string_lossy().to_string());
        let process_name = process.name().to_string_lossy().trim().to_string();
        if !process_name.is_empty() {
            metadata.executable_name = Some(process_name);
        }
    }

    build_fallback_app(pid, metadata)
}

fn build_fallback_app(pid: i32, metadata: FallbackAppMetadata) -> InstalledApp {
    if let Some(bundle_id) = metadata.bundle_id {
        return InstalledApp {
            name: metadata.name.unwrap_or_else(|| bundle_id.clone()),
            id: bundle_id,
        };
    }

    if let Some(executable_path) = metadata.executable_path {
        return InstalledApp {
            name: metadata
                .name
                .or(metadata.executable_name)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| executable_path.clone()),
            id: executable_path,
        };
    }

    let pid_id = format!("pid:{pid}");
    InstalledApp {
        name: metadata.name.unwrap_or_else(|| pid_id.clone()),
        id: pid_id,
    }
}

fn find_outermost_app(path: &Path) -> Option<InstalledApp> {
    let mut outermost: Option<&Path> = None;
    let mut current = Some(path);

    while let Some(p) = current {
        if is_app_bundle(p) {
            outermost = Some(p);
        }
        current = p.parent();
    }

    outermost.and_then(|p| {
        read_bundle_info(p).map(|info| InstalledApp {
            id: info.id,
            name: info.name,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> InstalledApp {
        InstalledApp {
            id: id.to_string(),
            name: id.to_string(),
        }
    }

    #[test]
    fn teams_modulehost_and_parent_share_one_mic_identity() {
        let snapshots = [1, 2, 3].map(|pid| MicProcessSnapshot {
            pid: Some(pid),
            is_running_input: Ok(true),
        });
        let apps = build_mic_using_apps(
            snapshots,
            |pid| match pid {
                1 => None,
                2 => Some(app("com.microsoft.teams2")),
                _ => Some(app("com.microsoft.teams2.other")),
            },
            |_| app("com.microsoft.teams2.modulehost"),
        )
        .unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].id, "com.microsoft.teams2");
        assert_eq!(apps[0].name, "Microsoft Teams");
        assert_eq!(apps[1].id, "com.microsoft.teams2.other");
    }

    #[test]
    fn test_build_mic_using_apps_errors_on_input_state_failure() {
        let snapshots = vec![MicProcessSnapshot {
            pid: Some(42),
            is_running_input: Err(crate::Error::AudioProcessState("pid 42".to_string())),
        }];

        let error = build_mic_using_apps(snapshots, |_| Some(app("resolved")), |_| app("fallback"))
            .unwrap_err();

        assert!(matches!(error, crate::Error::AudioProcessState(_)));
    }

    #[test]
    fn test_build_mic_using_apps_uses_fallback_for_unresolved_process() {
        let snapshots = vec![MicProcessSnapshot {
            pid: Some(7),
            is_running_input: Ok(true),
        }];

        let apps = build_mic_using_apps(
            snapshots,
            |_| None,
            |pid| InstalledApp {
                id: format!("pid:{pid}"),
                name: "Fallback".to_string(),
            },
        )
        .unwrap();

        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "pid:7");
        assert_eq!(apps[0].name, "Fallback");
    }

    #[test]
    fn test_select_apple_call_app_name_uses_only_running_app() {
        assert_eq!(
            select_apple_call_app_name(true, false, false, false),
            Some("FaceTime")
        );
        assert_eq!(
            select_apple_call_app_name(false, false, true, false),
            Some("iPhone Call")
        );
    }

    #[test]
    fn test_select_apple_call_app_name_uses_active_app_when_both_are_running() {
        assert_eq!(
            select_apple_call_app_name(true, true, true, false),
            Some("FaceTime")
        );
        assert_eq!(
            select_apple_call_app_name(true, false, true, true),
            Some("iPhone Call")
        );
    }

    #[test]
    fn test_select_apple_call_app_name_leaves_ambiguous_apps_unlabeled() {
        assert_eq!(select_apple_call_app_name(true, false, true, false), None);
    }

    #[test]
    fn test_label_apple_call_daemon_uses_detected_call_app_name() {
        let mut apps = vec![InstalledApp {
            id: "com.apple.avconferenced".to_string(),
            name: "avconferenced".to_string(),
        }];

        label_apple_call_daemon(&mut apps, Some("FaceTime"));

        assert_eq!(apps[0].id, "com.apple.avconferenced");
        assert_eq!(apps[0].name, "FaceTime");
    }

    #[test]
    fn test_label_apple_call_daemon_leaves_other_apps_unchanged() {
        let mut apps = vec![InstalledApp {
            id: "us.zoom.xos".to_string(),
            name: "zoom.us".to_string(),
        }];

        label_apple_call_daemon(&mut apps, Some("FaceTime"));

        assert_eq!(apps[0].name, "zoom.us");
    }

    #[test]
    fn test_build_fallback_app_prefers_bundle_identity() {
        let app = build_fallback_app(
            9,
            FallbackAppMetadata {
                bundle_id: Some("us.zoom.xos".to_string()),
                name: Some("zoom.us".to_string()),
                executable_path: Some(
                    "/Applications/zoom.us.app/Contents/MacOS/zoom.us".to_string(),
                ),
                executable_name: Some("zoom.us".to_string()),
            },
        );

        assert_eq!(app.id, "us.zoom.xos");
        assert_eq!(app.name, "zoom.us");
    }

    #[test]
    fn test_build_fallback_app_uses_executable_identity_when_bundle_missing() {
        let app = build_fallback_app(
            9,
            FallbackAppMetadata {
                name: Some("Recorder".to_string()),
                executable_path: Some("/tmp/recorder".to_string()),
                executable_name: Some("recorder".to_string()),
                ..Default::default()
            },
        );

        assert_eq!(app.id, "/tmp/recorder");
        assert_eq!(app.name, "Recorder");
    }

    #[test]
    fn test_build_fallback_app_uses_pid_when_no_metadata_exists() {
        let app = build_fallback_app(9, FallbackAppMetadata::default());

        assert_eq!(app.id, "pid:9");
        assert_eq!(app.name, "pid:9");
    }
}
