//! Native side effects of settings toggles, like shipping's `applySettingSideEffects` in
//! `settings/queries.ts`: applied after each write and once at startup from stored values.
//! The host installs [`NativeSettings`]; without it (tests, headless captures) nothing
//! touches the system.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anlg_desktop_identity::Channel;
use desktop_runtime::{Result, ServiceError};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// `tauri-plugin-autostart` with a LaunchAgent.
    LaunchAtLogin(bool),
    /// `windows::set_show_app_in_dock`: the macOS activation policy.
    ShowInDock(bool),
    /// `tray::set_tray_icon_visible`.
    ShowTrayIcon(bool),
    /// `icon::set_dock_icon`: one of shipping's bundled icons by resource name.
    DockIcon(&'static str),
}

/// `resolveAppIconName`'s choice for "default": the development icon for debug builds,
/// like shipping's `.dev` identifier, else the production icon.
pub const DEFAULT_ICON: &str = if cfg!(debug_assertions) {
    "dev"
} else {
    "stable"
};

/// `resolveDockIconName`: the `app_icon` choice in its dark variant when the app is dark.
pub fn dock_icon(icon: &str, theme: &str, system_dark: bool) -> Effect {
    let dark = theme == "dark" || (theme != "light" && system_dark);
    let icon = if icon == "default" {
        DEFAULT_ICON
    } else {
        icon
    };
    Effect::DockIcon(match (icon, dark) {
        ("anagram", false) => "anagram",
        ("anagram", true) => "anagram-dark",
        ("dev", false) => "dev",
        ("dev", true) => "dev-dark",
        ("staging", false) => "staging",
        ("staging", true) => "staging-dark",
        ("journal", _) => "journal",
        ("notepad", _) => "notepad",
        ("stone", _) => "stone",
        ("typewriter-key", _) => "typewriter-key",
        ("walnut", _) => "walnut",
        (_, false) => "stable",
        (_, true) => "stable-dark",
    })
}

/// Applies an effect through the installed adapter.
pub fn apply_effect(effect: Effect, cx: &gpui::App) -> Result<()> {
    match cx.try_global::<Installed>() {
        Some(adapter) => adapter.0.apply(effect),
        None => Ok(()),
    }
}

/// Settings whose stored values are re-applied at startup.
pub const KEYS: [&str; 3] = ["autostart", "show_app_in_dock", "show_tray_icon"];

/// The side effect a stored value has on this platform, if any.
pub fn effect(key: &str, value: &Value) -> Option<Effect> {
    let on = value.as_bool()?;
    match key {
        "autostart" => Some(Effect::LaunchAtLogin(on)),
        "show_app_in_dock" if cfg!(target_os = "macos") => Some(Effect::ShowInDock(on)),
        "show_tray_icon" => Some(Effect::ShowTrayIcon(on)),
        _ => None,
    }
}

pub trait SystemSettings: Send + Sync {
    fn apply(&self, effect: Effect) -> Result<()>;
}

#[derive(Clone)]
pub struct Installed(pub Arc<dyn SystemSettings>);

impl gpui::Global for Installed {}

/// Applies `key`'s side effect through the installed adapter.
pub fn apply(key: &str, value: &Value, cx: &gpui::App) -> Result<()> {
    match (effect(key, value), cx.try_global::<Installed>()) {
        (Some(effect), Some(adapter)) => adapter.0.apply(effect),
        _ => Ok(()),
    }
}

pub struct NativeSettings {
    pub login_item: LoginItem,
}

impl NativeSettings {
    pub fn current() -> Result<Self> {
        Ok(Self {
            login_item: LoginItem::current()?,
        })
    }

    pub fn for_profile(channel: Option<Channel>, profile: &Path) -> Result<Self> {
        Ok(Self {
            login_item: LoginItem::for_profile(channel, profile)?,
        })
    }
}

impl SystemSettings for NativeSettings {
    fn apply(&self, effect: Effect) -> Result<()> {
        match effect {
            Effect::LaunchAtLogin(on) => self.login_item.set(on),
            Effect::ShowInDock(on) => set_show_in_dock(on),
            Effect::ShowTrayIcon(on) => {
                super::tray::set_visible(on);
                Ok(())
            }
            Effect::DockIcon(name) => set_dock_icon(name),
        }
    }
}

/// A per-user login entry: a LaunchAgent on macOS, an XDG autostart entry on Linux, and an
/// `HKCU\...\Run` value on Windows. Named apart from the shipping app's entry so the preview
/// never replaces it.
pub struct LoginItem {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub directory: PathBuf,
}

const LOGIN_ITEM_PREFIX: &str = "Anarlog Native Preview";

fn scoped_login_item_name(channel: Option<Channel>, profile: Option<&Path>) -> String {
    if let Some(channel) = channel {
        return format!("{LOGIN_ITEM_PREFIX} ({})", channel.name());
    }
    let Some(profile) = profile else {
        return LOGIN_ITEM_PREFIX.into();
    };
    let canonical = std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf());
    #[cfg(target_os = "windows")]
    let canonical = strip_windows_verbatim_prefix(&canonical);
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    let suffix: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{LOGIN_ITEM_PREFIX} ({suffix})")
}

impl LoginItem {
    /// Relaunches this executable with the arguments it was started with (its profile).
    pub fn current() -> Result<Self> {
        Self::build(crate::platform::package::channel(), None)
    }

    /// Relaunches this executable with an entry scoped to the resolved channel or profile path so
    /// opening another profile never removes this profile's autostart registration.
    pub fn for_profile(channel: Option<Channel>, profile: &Path) -> Result<Self> {
        Self::build(channel, Some(profile))
    }

    fn build(channel: Option<Channel>, profile: Option<&Path>) -> Result<Self> {
        let program = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(failure)?;
        #[cfg(target_os = "windows")]
        let program = strip_windows_verbatim_prefix(&program);
        let directory = if cfg!(target_os = "windows") {
            PathBuf::new()
        } else {
            let home = std::env::home_dir().ok_or_else(|| failure("No home directory"))?;
            if cfg!(target_os = "macos") {
                home.join("Library/LaunchAgents")
            } else {
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .unwrap_or_else(|| home.join(".config"))
                    .join("autostart")
            }
        };
        Ok(Self {
            name: scoped_login_item_name(channel, profile),
            program,
            args: std::env::args().skip(1).collect(),
            directory,
        })
    }

    pub fn path(&self) -> PathBuf {
        let extension = if cfg!(target_os = "macos") {
            "plist"
        } else {
            "desktop"
        };
        self.directory.join(format!("{}.{extension}", self.name))
    }

    pub fn contents(&self) -> String {
        let command = std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned());
        if cfg!(target_os = "macos") {
            let arguments = command
                .map(|argument| format!("<string>{}</string>", xml_escape(&argument)))
                .collect::<String>();
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\">\n<dict>\n\
                 <key>Label</key>\n<string>{}</string>\n\
                 <key>ProgramArguments</key>\n<array>{arguments}</array>\n\
                 <key>RunAtLoad</key>\n<true/>\n\
                 </dict>\n</plist>\n",
                xml_escape(&self.name)
            )
        } else {
            let exec = command
                .map(|argument| desktop_quote(&argument))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "[Desktop Entry]\nType=Application\nVersion=1.0\nName={}\nExec={exec}\nStartupNotify=false\nTerminal=false\n",
                self.name
            )
        }
    }

    pub fn set(&self, enabled: bool) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            windows_autostart::set(&self.name, &self.program, &self.args, enabled)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let path = self.path();
            if enabled {
                std::fs::create_dir_all(&self.directory).map_err(failure)?;
                std::fs::write(&path, self.contents()).map_err(failure)
            } else {
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        Err(failure(error))
                    }
                    _ => Ok(()),
                }
            }
        }
    }
}

/// Removes the `\\?\` verbatim prefix produced by `Path::canonicalize` on Windows so Explorer's
/// Run key launches the executable reliably.
#[cfg(any(target_os = "windows", test))]
fn strip_windows_verbatim_prefix(path: &std::path::Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Formats a Windows `HKCU\...\Run` command line with quoted executable and escaped arguments.
#[cfg(any(target_os = "windows", test))]
fn windows_command(program: &std::path::Path, args: &[String]) -> String {
    let program = strip_windows_verbatim_prefix(program);
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(windows_quote_always(&program.to_string_lossy()));
    for arg in args {
        parts.push(windows_quote_arg(arg));
    }
    parts.join(" ")
}

#[cfg(any(target_os = "windows", test))]
fn windows_quote_always(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in text.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                for _ in 0..=backslashes {
                    out.push('\\');
                }
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    for _ in 0..backslashes {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(any(target_os = "windows", test))]
fn windows_quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        arg.to_owned()
    } else {
        windows_quote_always(arg)
    }
}

#[cfg(target_os = "windows")]
mod windows_autostart {
    use std::path::Path;

    use super::{Result, failure, windows_command};

    const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    const STARTUP_APPROVED_KEY: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    // Matches `auto-launch` (tauri-plugin-autostart): clears a Task Manager disabled override.
    const STARTUP_ENABLED: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    pub(super) fn set(name: &str, program: &Path, args: &[String], enabled: bool) -> Result<()> {
        if enabled {
            let key = windows_registry::CURRENT_USER
                .create(RUN_KEY)
                .map_err(failure)?;
            key.set_string(name, windows_command(program, args))
                .map_err(failure)?;
            if let Ok(approved) = windows_registry::CURRENT_USER
                .options()
                .read()
                .write()
                .open(STARTUP_APPROVED_KEY)
                && approved.get_type(name).is_ok()
            {
                let _ = approved.set_bytes(name, windows_registry::Type::Bytes, &STARTUP_ENABLED);
            }
            Ok(())
        } else {
            let Ok(key) = windows_registry::CURRENT_USER
                .options()
                .read()
                .write()
                .open(RUN_KEY)
            else {
                return Ok(());
            };
            if key.get_type(name).is_ok() {
                key.remove_value(name).map_err(failure)?;
            }
            Ok(())
        }
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Desktop Entry `Exec` quoting: arguments with reserved characters are double-quoted.
fn desktop_quote(argument: &str) -> String {
    if !argument.is_empty()
        && argument
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/-_.=:,+@".contains(c))
    {
        return argument.to_owned();
    }
    let escaped = argument
        .replace('\\', "\\\\\\\\")
        .replace('"', "\\\\\"")
        .replace('`', "\\\\`")
        .replace('$', "\\\\$");
    format!("\"{escaped}\"")
}

#[cfg(target_os = "macos")]
fn set_show_in_dock(show: bool) -> Result<()> {
    use objc2::{class, msg_send, runtime::AnyObject};
    // NSApplicationActivationPolicyRegular and NSApplicationActivationPolicyAccessory.
    let policy: isize = if show { 0 } else { 1 };
    let applied = unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let applied: bool = msg_send![app, setActivationPolicy: policy];
        applied
    };
    if applied {
        Ok(())
    } else {
        Err(failure("macOS did not change the Dock visibility."))
    }
}

#[cfg(not(target_os = "macos"))]
fn set_show_in_dock(_: bool) -> Result<()> {
    Ok(())
}

/// The icon's `.icns`, from the shipping app's sources in debug builds (as the icon plugin
/// does), else from the package's resources.
fn icon_path(name: &str) -> Result<PathBuf> {
    let path = crate::platform::package::Resources::current()
        .ok_or_else(|| failure("No native resources directory"))?
        .icon(name);
    if path.is_file() {
        Ok(path)
    } else {
        Err(failure(format!("Icon file not found: {}", path.display())))
    }
}

#[cfg(target_os = "macos")]
fn set_dock_icon(name: &str) -> Result<()> {
    use objc2::{
        class, msg_send,
        rc::{Allocated, Retained},
        runtime::AnyObject,
    };
    let path =
        std::ffi::CString::new(icon_path(name)?.to_string_lossy().into_owned()).map_err(failure)?;
    unsafe {
        let path: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: path.as_ptr()];
        let allocated: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
        let image: Option<Retained<AnyObject>> = msg_send![allocated, initWithContentsOfFile: path];
        let image = image.ok_or_else(|| failure(format!("Failed to load icon: {name}")))?;
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, setApplicationIconImage: &*image];
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon(name: &str) -> Result<()> {
    icon_path(name).map(|_| ())
}

fn failure(error: impl ToString) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_boolean_toggles_have_side_effects() {
        assert_eq!(
            effect("autostart", &json!(true)),
            Some(Effect::LaunchAtLogin(true))
        );
        assert_eq!(
            effect("show_tray_icon", &json!(false)),
            Some(Effect::ShowTrayIcon(false))
        );
        assert_eq!(
            effect("show_app_in_dock", &json!(false)),
            cfg!(target_os = "macos").then_some(Effect::ShowInDock(false))
        );
        assert_eq!(effect("autostart", &json!("yes")), None);
        assert_eq!(
            dock_icon("stable", "system", true),
            Effect::DockIcon("stable-dark")
        );
        assert_eq!(
            dock_icon("anagram", "light", true),
            Effect::DockIcon("anagram")
        );
        assert_eq!(
            dock_icon("walnut", "dark", false),
            Effect::DockIcon("walnut")
        );
        assert_eq!(effect("use_24_hour_time", &json!(true)), None);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn login_item_is_written_and_removed_in_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let item = LoginItem {
            name: "Anarlog Native Preview".into(),
            program: "/Applications/A & B.app/Contents/MacOS/desktop-gpui".into(),
            args: vec!["--profile".into(), "/tmp/my profile".into()],
            directory: directory.path().join("agents"),
        };
        item.set(true).unwrap();
        let written = std::fs::read_to_string(item.path()).unwrap();
        if cfg!(target_os = "macos") {
            assert!(written.contains("<string>/Applications/A &amp; B.app/Contents/MacOS/desktop-gpui</string><string>--profile</string><string>/tmp/my profile</string>"));
            assert!(written.contains("<key>RunAtLoad</key>\n<true/>"));
        } else {
            assert!(written.contains("Exec=\"/Applications/A & B.app/Contents/MacOS/desktop-gpui\" --profile \"/tmp/my profile\""));
        }
        item.set(false).unwrap();
        assert!(!item.path().exists());
        item.set(false).unwrap();
    }

    #[test]
    fn windows_login_item_command_quotes_paths_and_strips_verbatim_prefix() {
        assert_eq!(
            windows_command(
                Path::new(r"\\?\C:\Program Files\Anarlog\Anarlog.exe"),
                &["--profile".into(), r"C:\Users\Jane Doe\Anarlog\".into()],
            ),
            r#""C:\Program Files\Anarlog\Anarlog.exe" --profile "C:\Users\Jane Doe\Anarlog\\""#
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\Anarlog.exe")),
            PathBuf::from(r"\\server\share\Anarlog.exe")
        );
    }

    #[test]
    fn login_item_name_scopes_distinct_profiles_and_channels() {
        let dir = tempfile::tempdir().unwrap();
        let profile_a = dir.path().join("profile-a");
        let profile_b = dir.path().join("profile-b");
        std::fs::create_dir_all(&profile_a).unwrap();
        std::fs::create_dir_all(&profile_b).unwrap();

        let name_a = scoped_login_item_name(None, Some(&profile_a));
        let name_a_alias = scoped_login_item_name(None, Some(&profile_a.join(".")));
        let name_b = scoped_login_item_name(None, Some(&profile_b));
        let name_stable = scoped_login_item_name(Some(Channel::Stable), Some(&profile_a));
        let name_staging = scoped_login_item_name(Some(Channel::Staging), Some(&profile_a));

        assert_eq!(name_a, name_a_alias);
        assert_ne!(name_a, name_b);
        assert_ne!(name_a, name_stable);
        assert_ne!(name_stable, name_staging);
    }
}
