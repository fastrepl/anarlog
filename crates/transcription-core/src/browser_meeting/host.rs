//! Shared browser native-messaging host discovery, validation, and manifest registration helpers.
//!
//! Both the Tauri desktop shell and GPUI desktop runtime use these rules so channels never share
//! an extension or host manifest, and packaged builds fail closed on mismatched configs.

use std::path::{Path, PathBuf};

use crate::browser_meeting::ENDPOINT_DIR_NAME;

/// What packaging writes beside the bundled extension: this channel's pinned extension id, derived
/// from its public key, and native host name.
pub const PACKAGED_CONFIG: &str = "browser-meeting-extension/native-host.json";
pub const PACKAGED_CONFIG_VERSION: u32 = 1;
/// Qualification override in debug builds only; packaged builds read [`PACKAGED_CONFIG`].
pub const DEV_EXTENSION_ID_ENV: &str = "ANARLOG_BROWSER_MEETING_EXTENSION_ID";
/// Bundled native-messaging host binary name located beside the app executable.
pub const NATIVE_HOST_BINARY_NAME: &str = "char-chrome-native-host";

#[cfg(target_os = "macos")]
pub const BROWSER_FOLDERS: &[&str] = &[
    "Google/Chrome",
    "Google/Chrome Beta",
    "Google/Chrome Dev",
    "Google/Chrome Canary",
    "Chromium",
    "BraveSoftware/Brave-Browser",
    "Microsoft Edge",
    "Arc/User Data",
];
#[cfg(target_os = "linux")]
pub const BROWSER_FOLDERS: &[&str] = &[
    "google-chrome",
    "chromium",
    "BraveSoftware/Brave-Browser",
    "microsoft-edge",
];
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub const BROWSER_FOLDERS: &[&str] = &[];

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PackagedConfig {
    version: u32,
    extension_id: String,
    native_host: String,
}

/// The native-messaging host name for this build's channel, so channels never share an extension.
/// The App Store build (`com.hyprnote.desktop`) and unknown identifiers have none: the sandbox
/// can't serve the bridge. Matches `prepare-meeting-helpers.mjs`'s channels.
pub fn host_name(identifier: &str) -> Option<&'static str> {
    match identifier {
        "com.hyprnote.stable" => Some("so.anarlog.browser_meeting"),
        "com.hyprnote.nightly" => Some("so.anarlog.nightly.browser_meeting"),
        "com.hyprnote.staging" => Some("so.anarlog.staging.browser_meeting"),
        "com.hyprnote.dev" => Some("so.anarlog.dev.browser_meeting"),
        _ => None,
    }
}

/// A Chrome extension id: 32 letters `a`–`p` (a hex SHA-256 prefix shifted into letters).
pub fn is_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

/// Canonical Chrome extension origin string used in native-messaging manifests and socket admission.
pub fn allowed_origin(extension_id: &str) -> String {
    format!("chrome-extension://{extension_id}/")
}

/// The extension id this channel's packaged config pins. Fails closed: an absent, unreadable or
/// newer config, another channel's host, or a malformed id turns the bridge off.
pub fn packaged_extension_id(path: &Path, identifier: &str) -> Result<String, String> {
    let host = host_name(identifier).ok_or("this build has no Meet bridge")?;
    let bytes = std::fs::read(path)
        .map_err(|error| format!("no packaged Meet extension config: {error}"))?;
    let config: PackagedConfig = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid packaged Meet extension config: {error}"))?;
    if config.version != PACKAGED_CONFIG_VERSION {
        return Err(format!(
            "unsupported packaged Meet extension config version {}",
            config.version
        ));
    }
    if config.native_host != host {
        return Err(format!(
            "the packaged Meet extension is for {}, not {host}",
            config.native_host
        ));
    }
    if !is_extension_id(&config.extension_id) {
        return Err("the packaged Meet extension id is not a Chrome extension id".into());
    }
    Ok(config.extension_id)
}

/// Resolves the allowed browser-meeting extension id for a desktop shell:
/// - App Store builds always fail closed.
/// - Debug builds honor `ANARLOG_BROWSER_MEETING_EXTENSION_ID` when set.
/// - Otherwise reads `<resource_dir>/browser-meeting-extension/native-host.json`.
pub fn resolve_extension_id(
    identifier: &str,
    resource_dir: Option<&Path>,
    is_app_store: bool,
) -> Result<String, String> {
    let dev_override = cfg!(debug_assertions)
        .then(|| std::env::var(DEV_EXTENSION_ID_ENV).ok())
        .flatten();
    resolve_extension_id_with_dev_override(
        identifier,
        resource_dir,
        is_app_store,
        dev_override.as_deref(),
    )
}

fn resolve_extension_id_with_dev_override(
    identifier: &str,
    resource_dir: Option<&Path>,
    is_app_store: bool,
    dev_override: Option<&str>,
) -> Result<String, String> {
    if is_app_store {
        return Err("the App Store build can't serve the Meet bridge".into());
    }
    if let Some(id) = dev_override {
        host_name(identifier).ok_or("this build has no Meet bridge")?;
        return is_extension_id(id)
            .then(|| id.to_string())
            .ok_or_else(|| format!("{DEV_EXTENSION_ID_ENV} is not a Chrome extension id"));
    }
    let resource_dir = resource_dir.ok_or("no resource directory for Meet extension config")?;
    packaged_extension_id(&resource_dir.join(PACKAGED_CONFIG), identifier)
}

/// Base directory holding Chromium-family user data folders where `NativeMessagingHosts` live.
pub fn browsers_base() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::data_dir()
    } else {
        dirs::config_dir()
    }
}

/// Shared directory where the browser-meeting Unix socket and endpoint record are stored.
pub fn endpoint_dir() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join(ENDPOINT_DIR_NAME))
}

/// Writes the host manifest into each installed browser's folder under `base`, recording every
/// written manifest path in `written` as soon as it is written so callers can roll back partial
/// registrations without removing pre-existing manifests from other folders.
pub fn register_host_tracking(
    base: &Path,
    host_name: &str,
    host_path: &Path,
    extension_id: &str,
    written: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    let manifest = serde_json::json!({
        "name": host_name,
        "description": "Anarlog Google Meet bridge",
        "path": host_path,
        "type": "stdio",
        "allowed_origins": [allowed_origin(extension_id)],
    });
    let payload = serde_json::to_vec_pretty(&manifest)?;
    for folder in BROWSER_FOLDERS {
        let browser = base.join(folder);
        if !browser.is_dir() {
            continue;
        }
        let hosts = browser.join("NativeMessagingHosts");
        std::fs::create_dir_all(&hosts)?;
        let path = hosts.join(format!("{host_name}.json"));
        std::fs::write(&path, &payload)?;
        written.push(path);
    }
    Ok(())
}

/// Writes the host manifest into each installed browser's folder under `base`; browsers that are
/// not installed get nothing. Returns the manifests written.
pub fn register_host(
    base: &Path,
    host_name: &str,
    host_path: &Path,
    extension_id: &str,
) -> std::io::Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    register_host_tracking(base, host_name, host_path, extension_id, &mut written)?;
    Ok(written)
}

/// Removes the host manifest from every known browser folder under `base`.
pub fn unregister_host(base: &Path, host_name: &str) -> std::io::Result<()> {
    for folder in BROWSER_FOLDERS {
        let path = base
            .join(folder)
            .join("NativeMessagingHosts")
            .join(format!("{host_name}.json"));
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abcdefghijklmnopabcdefghijklmnop";

    fn packaged(json: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-host.json");
        std::fs::write(&path, json).unwrap();
        (dir, path)
    }

    #[test]
    fn host_name_maps_each_direct_channel_and_rejects_app_store() {
        assert_eq!(
            host_name("com.hyprnote.stable"),
            Some("so.anarlog.browser_meeting")
        );
        assert_eq!(
            host_name("com.hyprnote.nightly"),
            Some("so.anarlog.nightly.browser_meeting")
        );
        assert_eq!(
            host_name("com.hyprnote.staging"),
            Some("so.anarlog.staging.browser_meeting")
        );
        assert_eq!(
            host_name("com.hyprnote.dev"),
            Some("so.anarlog.dev.browser_meeting")
        );
        assert_eq!(host_name("com.hyprnote.desktop"), None);
        assert_eq!(host_name("unknown"), None);
    }

    #[test]
    fn allowed_origin_formats_chrome_extension_origin() {
        assert_eq!(allowed_origin(ID), format!("chrome-extension://{ID}/"));
    }

    #[test]
    fn only_this_channels_packaged_extension_turns_the_bridge_on() {
        let config = |host: &str, id: &str| {
            format!(r#"{{"version":1,"extensionId":"{id}","nativeHost":"{host}"}}"#)
        };
        let (_dir, path) = packaged(&config("so.anarlog.nightly.browser_meeting", ID));
        assert_eq!(
            packaged_extension_id(&path, "com.hyprnote.nightly"),
            Ok(ID.to_string())
        );

        for identifier in [
            "com.hyprnote.stable",
            "com.hyprnote.desktop",
            "so.anarlog.Anarlog",
        ] {
            assert!(
                packaged_extension_id(&path, identifier).is_err(),
                "{identifier}"
            );
        }
        assert!(
            packaged_extension_id(&path.with_file_name("absent.json"), "com.hyprnote.nightly")
                .is_err()
        );
        for broken in [
            config(
                "so.anarlog.nightly.browser_meeting",
                "abcdefghijklmnopabcdefghijklmnoq",
            ),
            config("so.anarlog.nightly.browser_meeting", &ID.to_uppercase()),
            config("so.anarlog.nightly.browser_meeting", &ID[..31]),
            config("so.anarlog.nightly.browser_meeting", &format!("{ID}a")),
            config("so.anarlog.nightly.browser_meeting", ""),
            r#"{"version":2,"extensionId":"abcdefghijklmnopabcdefghijklmnop","nativeHost":"so.anarlog.nightly.browser_meeting"}"#.into(),
            r#"{"version":1,"extensionId":"abcdefghijklmnopabcdefghijklmnop","nativeHost":"so.anarlog.nightly.browser_meeting","key":"x"}"#.into(),
            r#"{"version":1,"nativeHost":"so.anarlog.nightly.browser_meeting"}"#.into(),
            "not json".into(),
        ] {
            let (_dir, path) = packaged(&broken);
            assert!(
                packaged_extension_id(&path, "com.hyprnote.nightly").is_err(),
                "{broken}"
            );
        }
    }

    #[test]
    fn resolve_extension_id_enforces_app_store_and_dev_override_validation() {
        let resources = tempfile::tempdir().unwrap();
        let packaged_path = resources.path().join(PACKAGED_CONFIG);
        std::fs::create_dir_all(packaged_path.parent().unwrap()).unwrap();
        std::fs::write(
            &packaged_path,
            format!(
                r#"{{"version":1,"extensionId":"{ID}","nativeHost":"so.anarlog.dev.browser_meeting"}}"#
            ),
        )
        .unwrap();

        assert!(
            resolve_extension_id_with_dev_override(
                "com.hyprnote.dev",
                Some(resources.path()),
                true,
                Some(ID),
            )
            .is_err()
        );
        assert_eq!(
            resolve_extension_id_with_dev_override(
                "com.hyprnote.dev",
                Some(resources.path()),
                false,
                None,
            ),
            Ok(ID.to_string())
        );
        let other_id = "ponmlkjihgfedcbaponmlkjihgfedcba";
        assert_eq!(
            resolve_extension_id_with_dev_override("com.hyprnote.dev", None, false, Some(other_id),),
            Ok(other_id.to_string())
        );
        assert!(
            resolve_extension_id_with_dev_override(
                "com.hyprnote.dev",
                None,
                false,
                Some("not-valid"),
            )
            .is_err()
        );
        assert!(
            resolve_extension_id_with_dev_override(
                "com.hyprnote.desktop",
                None,
                false,
                Some(other_id),
            )
            .is_err()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn host_manifests_go_only_to_installed_browsers_and_come_back_out() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join(BROWSER_FOLDERS[0])).unwrap();
        let written = register_host(
            base.path(),
            "so.anarlog.dev.browser_meeting",
            Path::new("/Applications/Anarlog.app/Contents/MacOS/char-chrome-native-host"),
            ID,
        )
        .unwrap();
        assert_eq!(written.len(), 1);
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written[0]).unwrap()).unwrap();
        assert_eq!(
            manifest["allowed_origins"],
            serde_json::json!([format!("chrome-extension://{ID}/")])
        );
        assert!(!base.path().join(BROWSER_FOLDERS[1]).exists());

        unregister_host(base.path(), "so.anarlog.dev.browser_meeting").unwrap();
        assert!(!written[0].exists());
    }
}
