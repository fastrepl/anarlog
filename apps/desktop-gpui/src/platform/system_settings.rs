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
    #[cfg(target_os = "macos")]
    RequestScreenRecording,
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
        #[cfg(target_os = "macos")]
        "capture_shared_screens" if on => Some(Effect::RequestScreenRecording),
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
            #[cfg(target_os = "macos")]
            Effect::RequestScreenRecording => super::permissions::enable_screen_recording(),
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
    pub channel: Option<Channel>,
    /// Stable pre-pointer sandbox launch identity, or the channel root.
    pub profile: Option<PathBuf>,
}

const LOGIN_ITEM_PREFIX: &str = "Anarlog Native Preview";

fn normalize_identity_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    let owned = strip_windows_verbatim_prefix(path);
    #[cfg(not(target_os = "windows"))]
    let owned = path.to_path_buf();
    let absolute = if owned.is_absolute() {
        owned
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(owned)
    } else {
        owned
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        #[cfg(target_os = "windows")]
        return strip_windows_verbatim_prefix(&canonical);
        #[cfg(not(target_os = "windows"))]
        return canonical;
    }

    // Clean lexical `.` / `..` components, then canonicalize the deepest existing ancestor so
    // symlinks in parent directories (e.g. `/var` -> `/private/var`) stay stable even if the
    // sandbox directory was moved or does not exist yet.
    let mut cleaned = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }

    let mut existing = cleaned.as_path();
    let mut tail = Vec::new();
    let canonical_base = loop {
        if let Ok(canonical) = std::fs::canonicalize(existing) {
            break canonical;
        }
        let Some(name) = existing.file_name() else {
            break existing.to_path_buf();
        };
        tail.push(name.to_os_string());
        match existing.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => existing = parent,
            _ => break PathBuf::new(),
        }
    };

    let mut result = canonical_base;
    for component in tail.into_iter().rev() {
        result.push(component);
    }
    #[cfg(target_os = "windows")]
    let result = strip_windows_verbatim_prefix(&result);
    result
}

fn paths_match(a: &Path, b: &Path) -> bool {
    let a = normalize_identity_path(a);
    let b = normalize_identity_path(b);
    if cfg!(target_os = "windows") {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn default_sandbox_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".anarlog-gpui-sandbox"))
}

fn extract_profile_arg(args: &[String]) -> Option<PathBuf> {
    let mut profile = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--profile" {
            if let Some(dir) = iter.next() {
                profile = Some(PathBuf::from(dir));
            }
        } else if let Some(dir) = arg.strip_prefix("--profile=") {
            profile = Some(PathBuf::from(dir));
        }
    }
    profile
}

fn scoped_login_item_name(channel: Option<Channel>, profile: Option<&Path>) -> String {
    if let Some(channel) = channel {
        return format!("{LOGIN_ITEM_PREFIX} ({})", channel.name());
    }
    let Some(profile) = profile else {
        return LOGIN_ITEM_PREFIX.into();
    };
    let canonical = normalize_identity_path(profile);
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

    /// Relaunches this executable with an entry scoped to the channel or stable launch profile
    /// path so opening another profile never removes this profile's autostart registration and
    /// moving sandbox storage keeps the same entry name.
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
            channel,
            profile: profile.map(Path::to_path_buf),
        })
    }

    fn path_for(&self, name: &str) -> PathBuf {
        let extension = if cfg!(target_os = "macos") {
            "plist"
        } else {
            "desktop"
        };
        self.directory.join(format!("{name}.{extension}"))
    }

    pub fn path(&self) -> PathBuf {
        self.path_for(&self.name)
    }

    fn legacy_command_matches(&self, legacy_program: &Path, legacy_args: &[String]) -> bool {
        if let Some(legacy_profile) = extract_profile_arg(legacy_args) {
            if self.channel.is_some() {
                return false;
            }
            let current_profile = self
                .profile
                .clone()
                .or_else(|| extract_profile_arg(&self.args));
            return current_profile.is_some_and(|current| paths_match(&legacy_profile, &current));
        }
        if !paths_match(legacy_program, &self.program) {
            return false;
        }
        if self.channel.is_some() {
            return true;
        }
        if let Some(explicit) = extract_profile_arg(&self.args) {
            return default_sandbox_path().is_some_and(|default| paths_match(&explicit, &default));
        }
        match (&self.profile, default_sandbox_path()) {
            (Some(profile), Some(default)) => paths_match(profile, &default),
            _ => true,
        }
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
            windows_autostart::set(
                &self.name,
                &self.program,
                &self.args,
                enabled,
                |legacy_program, legacy_args| {
                    self.legacy_command_matches(legacy_program, legacy_args)
                },
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            let path = self.path();
            if enabled {
                std::fs::create_dir_all(&self.directory).map_err(failure)?;
                std::fs::write(&path, self.contents()).map_err(failure)?;
            } else {
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(failure(error));
                    }
                    _ => {}
                }
            }
            if self.name != LOGIN_ITEM_PREFIX {
                let legacy_path = self.path_for(LOGIN_ITEM_PREFIX);
                if let Ok(contents) = std::fs::read_to_string(&legacy_path) {
                    let parsed = if cfg!(target_os = "macos") {
                        parse_plist_program_arguments(&contents)
                    } else {
                        parse_desktop_exec(&contents)
                    };
                    if let Some((legacy_program, legacy_args)) = parsed
                        && self.legacy_command_matches(&legacy_program, &legacy_args)
                    {
                        match std::fs::remove_file(&legacy_path) {
                            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                                return Err(failure(error));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(())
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

#[cfg(any(target_os = "windows", test))]
fn parse_windows_command(cmdline: &str) -> Option<(PathBuf, Vec<String>)> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut backslashes = 0usize;

    for ch in cmdline.chars() {
        match ch {
            '\\' => {
                in_token = true;
                backslashes += 1;
            }
            '"' => {
                in_token = true;
                for _ in 0..(backslashes / 2) {
                    current.push('\\');
                }
                if backslashes % 2 == 1 {
                    current.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
                backslashes = 0;
            }
            ' ' | '\t' if !in_quotes => {
                for _ in 0..backslashes {
                    current.push('\\');
                }
                backslashes = 0;
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                for _ in 0..backslashes {
                    current.push('\\');
                }
                backslashes = 0;
                current.push(ch);
            }
        }
    }
    for _ in 0..backslashes {
        current.push('\\');
    }
    if in_token {
        args.push(current);
    }
    let mut iter = args.into_iter();
    let program = PathBuf::from(iter.next()?);
    Some((program, iter.collect()))
}

#[cfg(target_os = "windows")]
mod windows_autostart {
    use std::path::Path;

    use super::{LOGIN_ITEM_PREFIX, Result, failure, parse_windows_command, windows_command};

    const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    const STARTUP_APPROVED_KEY: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    // Matches `auto-launch` (tauri-plugin-autostart): clears a Task Manager disabled override.
    const STARTUP_ENABLED: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    pub(super) fn set(
        name: &str,
        program: &Path,
        args: &[String],
        enabled: bool,
        legacy_matches: impl Fn(&Path, &[String]) -> bool,
    ) -> Result<()> {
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
            if name != LOGIN_ITEM_PREFIX {
                remove_matching_legacy(&key, &legacy_matches)?;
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
            if name != LOGIN_ITEM_PREFIX {
                remove_matching_legacy(&key, &legacy_matches)?;
            }
            Ok(())
        }
    }

    fn remove_matching_legacy(
        key: &windows_registry::Key,
        legacy_matches: &impl Fn(&Path, &[String]) -> bool,
    ) -> Result<()> {
        let Ok(cmdline) = key.get_string(LOGIN_ITEM_PREFIX) else {
            return Ok(());
        };
        if let Some((legacy_program, legacy_args)) = parse_windows_command(&cmdline)
            && legacy_matches(&legacy_program, &legacy_args)
        {
            key.remove_value(LOGIN_ITEM_PREFIX).map_err(failure)?;
        }
        Ok(())
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(any(not(target_os = "windows"), test))]
fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

#[cfg(any(not(target_os = "windows"), test))]
fn parse_plist_program_arguments(contents: &str) -> Option<(PathBuf, Vec<String>)> {
    let (_, after_key) = contents.split_once("<key>ProgramArguments</key>")?;
    let (_, after_array) = after_key.split_once("<array>")?;
    let (array_body, _) = after_array.split_once("</array>")?;
    let mut args = Vec::new();
    let mut rest = array_body;
    while let Some((_, after_open)) = rest.split_once("<string>") {
        let (value, tail) = after_open.split_once("</string>")?;
        args.push(xml_unescape(value));
        rest = tail;
    }
    let mut iter = args.into_iter();
    let program = PathBuf::from(iter.next()?);
    Some((program, iter.collect()))
}

#[cfg(any(not(target_os = "windows"), test))]
fn parse_desktop_exec(contents: &str) -> Option<(PathBuf, Vec<String>)> {
    let mut in_entry = false;
    let mut exec_raw = None;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if in_entry && let Some(value) = trimmed.strip_prefix("Exec=") {
            exec_raw = Some(value);
            break;
        }
    }
    let exec_raw = exec_raw?;

    // Pass 1: Desktop Entry string-value unescaping (`\\`, `\s`, `\n`, `\t`, `\r`).
    let mut unescaped = String::with_capacity(exec_raw.len());
    let mut chars = exec_raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => unescaped.push('\\'),
                Some('s') => unescaped.push(' '),
                Some('n') => unescaped.push('\n'),
                Some('t') => unescaped.push('\t'),
                Some('r') => unescaped.push('\r'),
                Some(other) => {
                    unescaped.push('\\');
                    unescaped.push(other);
                }
                None => unescaped.push('\\'),
            }
        } else {
            unescaped.push(ch);
        }
    }

    // Pass 2: Desktop Entry `Exec` tokenization (double-quoted strings unescape `\\`, `\"`, `` \` ``, `\$`).
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut chars = unescaped.chars();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            } else if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            in_token = true;
        } else if ch.is_ascii_whitespace() {
            if in_token {
                args.push(std::mem::take(&mut current));
                in_token = false;
            }
        } else {
            in_token = true;
            current.push(ch);
        }
    }
    if in_token {
        args.push(current);
    }
    let mut iter = args.into_iter();
    let program = PathBuf::from(iter.next()?);
    Some((program, iter.collect()))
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

    #[cfg(target_os = "macos")]
    #[test]
    fn screen_recording_access_is_requested_only_on_explicit_enable() {
        let key = "capture_shared_screens";
        assert_eq!(
            effect(key, &json!(true)),
            Some(Effect::RequestScreenRecording)
        );
        assert_eq!(effect(key, &json!(false)), None);
        assert!(
            !KEYS.contains(&key),
            "startup must not request screen access"
        );
    }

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
            channel: None,
            profile: None,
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
        let cmd = windows_command(
            Path::new(r"\\?\C:\Program Files\Anarlog\Anarlog.exe"),
            &["--profile".into(), r"C:\Users\Jane Doe\Anarlog\".into()],
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\Anarlog\Anarlog.exe" --profile "C:\Users\Jane Doe\Anarlog\\""#
        );
        assert_eq!(
            parse_windows_command(&cmd),
            Some((
                PathBuf::from(r"C:\Program Files\Anarlog\Anarlog.exe"),
                vec!["--profile".into(), r"C:\Users\Jane Doe\Anarlog\".into()],
            ))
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

        // Moving sandbox storage away (leaving only the original pre-pointer path) keeps the
        // same scoped name rather than hashing the relocated storage root.
        std::fs::remove_dir_all(&profile_a).unwrap();
        assert_eq!(scoped_login_item_name(None, Some(&profile_a)), name_a);
    }

    #[test]
    fn legacy_login_entry_cleanup_removes_matching_profile_without_touching_others() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("agents");
        let profile_a = dir.path().join("sandbox-a");
        let profile_b = dir.path().join("sandbox-b");
        std::fs::create_dir_all(&profile_a).unwrap();
        std::fs::create_dir_all(&profile_b).unwrap();
        let program = PathBuf::from("/Applications/Anarlog.app/Contents/MacOS/desktop-gpui");

        let legacy_a = LoginItem {
            name: LOGIN_ITEM_PREFIX.into(),
            program: program.clone(),
            args: vec!["--profile".into(), profile_a.to_string_lossy().into_owned()],
            directory: agents.clone(),
            channel: None,
            profile: Some(profile_a.clone()),
        };
        let item_a = LoginItem {
            name: scoped_login_item_name(None, Some(&profile_a)),
            program: program.clone(),
            args: vec!["--profile".into(), profile_a.to_string_lossy().into_owned()],
            directory: agents.clone(),
            channel: None,
            profile: Some(profile_a.clone()),
        };
        let item_b = LoginItem {
            name: scoped_login_item_name(None, Some(&profile_b)),
            program: program.clone(),
            args: vec!["--profile".into(), profile_b.to_string_lossy().into_owned()],
            directory: agents.clone(),
            channel: None,
            profile: Some(profile_b.clone()),
        };
        let item_stable = LoginItem {
            name: scoped_login_item_name(Some(Channel::Stable), None),
            program: program.clone(),
            args: Vec::new(),
            directory: agents.clone(),
            channel: Some(Channel::Stable),
            profile: None,
        };
        let item_staging = LoginItem {
            name: scoped_login_item_name(Some(Channel::Staging), None),
            program: PathBuf::from("/Applications/Anarlog Staging.app/Contents/MacOS/desktop-gpui"),
            args: Vec::new(),
            directory: agents.clone(),
            channel: Some(Channel::Staging),
            profile: None,
        };

        // Cross-platform command matching covers Windows, Linux, and macOS legacy entries.
        assert!(item_a.legacy_command_matches(&program, &legacy_a.args));
        assert!(!item_b.legacy_command_matches(&program, &legacy_a.args));
        assert!(!item_stable.legacy_command_matches(&program, &legacy_a.args));
        assert!(item_stable.legacy_command_matches(&program, &[]));
        assert!(!item_staging.legacy_command_matches(&program, &[]));
        assert!(!item_a.legacy_command_matches(&program, &[]));

        // Verify plist and desktop entry parsers round-trip special characters.
        let desktop = format!(
            "[Desktop Entry]\nType=Application\nName={LOGIN_ITEM_PREFIX}\nExec={} --profile {}\n",
            desktop_quote("/opt/A & B/anarlog"),
            desktop_quote(r#"/tmp/my "sandbox"\dir"#),
        );
        assert_eq!(
            parse_desktop_exec(&desktop),
            Some((
                PathBuf::from("/opt/A & B/anarlog"),
                vec!["--profile".into(), r#"/tmp/my "sandbox"\dir"#.into()],
            ))
        );
        let plist = "<?xml version=\"1.0\"?>\n<plist><dict><key>ProgramArguments</key><array><string>/Applications/A &amp; B.app/desktop-gpui</string><string>--profile</string><string>/tmp/p &lt;1&gt;</string></array></dict></plist>";
        assert_eq!(
            parse_plist_program_arguments(plist),
            Some((
                PathBuf::from("/Applications/A & B.app/desktop-gpui"),
                vec!["--profile".into(), "/tmp/p <1>".into()],
            ))
        );

        #[cfg(not(target_os = "windows"))]
        {
            // Seed legacy unscoped entry for profile A.
            legacy_a.set(true).unwrap();
            assert!(legacy_a.path().exists());

            // Opening/toggling another profile or channel leaves profile A's legacy entry intact.
            item_b.set(false).unwrap();
            item_stable.set(false).unwrap();
            assert!(legacy_a.path().exists());

            // Enabling profile A migrates the legacy entry to the scoped entry.
            item_a.set(true).unwrap();
            assert!(item_a.path().exists());
            assert!(!legacy_a.path().exists());

            // Re-seed legacy entry and disable profile A -> removes both scoped and legacy.
            legacy_a.set(true).unwrap();
            item_a.set(false).unwrap();
            assert!(!item_a.path().exists());
            assert!(!legacy_a.path().exists());

            // Seed legacy channel entry for Stable; Staging leaves it intact, Stable removes it.
            let legacy_stable = LoginItem {
                name: LOGIN_ITEM_PREFIX.into(),
                program: program.clone(),
                args: Vec::new(),
                directory: agents,
                channel: Some(Channel::Stable),
                profile: None,
            };
            legacy_stable.set(true).unwrap();
            item_staging.set(false).unwrap();
            assert!(legacy_stable.path().exists());
            item_stable.set(false).unwrap();
            assert!(!legacy_stable.path().exists());
        }
    }
}
