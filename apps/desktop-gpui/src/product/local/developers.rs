//! The Developers page's local tools, ported from shipping's `embedded_cli.rs` and
//! `agent_skills.rs`: the bundled CLI installed as a managed symlink, and the Anarlog agent skill.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliState {
    Installed,
    /// Managed binary is verified at `install_path` (usable directly via absolute path, e.g. MCP),
    /// but another executable earlier on PATH shadows command-name lookup.
    Shadowed,
    Missing,
    Conflict,
    Unsupported,
    ResourceMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliStatus {
    pub supported: bool,
    pub command_name: String,
    pub install_path: String,
    pub state: CliState,
    pub details: Option<String>,
    /// True on Windows when an unmanaged/legacy file at `install_path` can be replaced
    /// non-destructively by moving it aside to a kept backup path.
    pub can_replace_with_backup: bool,
}

impl CliStatus {
    /// Whether an Anarlog-managed CLI binary is verified at `install_path` and safe to invoke via
    /// its absolute path (such as MCP configuration), even if PATH lookup is shadowed.
    pub fn managed_binary_ready(&self) -> bool {
        matches!(self.state, CliState::Installed | CliState::Shadowed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliReplaceOutcome {
    pub status: CliStatus,
    pub backup_path: Option<PathBuf>,
}

#[derive(Clone)]
pub struct DeveloperTools {
    pub bundled_cli: PathBuf,
    pub home: PathBuf,
    pub command_name: &'static str,
    pub version: &'static str,
}

impl DeveloperTools {
    pub fn install_path(&self) -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let data_local =
                dirs::data_local_dir().unwrap_or_else(|| self.home.join("AppData").join("Local"));
            windows_install_path(&data_local, self.command_name)
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.home.join(".local/bin").join(self.command_name)
        }
    }

    pub fn cli_status(&self) -> CliStatus {
        let install_path = self.install_path();
        let status = |supported, state, details: Option<&str>, can_replace_with_backup| CliStatus {
            supported,
            command_name: self.command_name.into(),
            install_path: install_path.display().to_string(),
            state,
            details: details.map(Into::into),
            can_replace_with_backup,
        };
        if !cfg!(any(unix, target_os = "windows")) {
            return status(
                false,
                CliState::Unsupported,
                Some("Bundled CLI installation is not yet available on this platform."),
                false,
            );
        }
        if !self.bundled_cli.is_file() {
            return status(
                true,
                CliState::ResourceMissing,
                Some("The CLI is not included in this build of Anarlog."),
                false,
            );
        }
        #[cfg(target_os = "windows")]
        {
            return match classify_windows(&install_path, &self.bundled_cli) {
                Ok(WindowsCliCheck::Installed) => status(
                    true,
                    CliState::Installed,
                    windows_details(CliState::Installed, &install_path).as_deref(),
                    false,
                ),
                Ok(WindowsCliCheck::Shadowed(detail)) => {
                    status(true, CliState::Shadowed, Some(&detail), false)
                }
                Ok(WindowsCliCheck::Missing) => status(
                    true,
                    CliState::Missing,
                    windows_details(CliState::Missing, &install_path).as_deref(),
                    false,
                ),
                Ok(WindowsCliCheck::UnmanagedFile(detail)) => {
                    status(true, CliState::Conflict, Some(&detail), true)
                }
                Ok(WindowsCliCheck::Conflict(detail)) => {
                    status(true, CliState::Conflict, Some(&detail), false)
                }
                Err(error) => status(true, CliState::Conflict, Some(&error), false),
            };
        }
        #[cfg(not(target_os = "windows"))]
        match classify(&install_path, &self.managed_path()) {
            Ok(state) => status(true, state, details(state, &install_path).as_deref(), false),
            Err(error) => status(true, CliState::Conflict, Some(&error), false),
        }
    }

    pub fn install_cli(&self) -> Result<CliStatus, String> {
        let status = self.cli_status();
        match status.state {
            CliState::Unsupported | CliState::ResourceMissing => return Ok(status),
            CliState::Conflict => {
                return Err(status.details.unwrap_or_else(|| {
                    format!(
                        "Another file already exists at {}. Move it before installing the Anarlog CLI.",
                        status.install_path
                    )
                }));
            }
            CliState::Installed | CliState::Shadowed | CliState::Missing => {}
        }
        #[cfg(target_os = "windows")]
        {
            let install_path = self.install_path();
            windows_copy_replace(&self.bundled_cli, &install_path)?;
            windows_cli::add_to_user_path(&install_path)?;
            return Ok(self.cli_status());
        }
        #[cfg(not(target_os = "windows"))]
        {
            install_managed(
                &self.bundled_cli,
                &self.managed_path(),
                &self.install_path(),
            )?;
            Ok(self.cli_status())
        }
    }

    /// Explicitly replaces an unmanaged or legacy Windows CLI binary by moving the existing file
    /// aside to a unique kept backup path (never deleted) before publishing the managed binary.
    pub fn replace_cli_keeping_backup(&self) -> Result<CliReplaceOutcome, String> {
        let status = self.cli_status();
        match status.state {
            CliState::Unsupported | CliState::ResourceMissing => {
                return Ok(CliReplaceOutcome {
                    status,
                    backup_path: None,
                });
            }
            CliState::Conflict if !status.can_replace_with_backup => {
                return Err(status.details.unwrap_or_else(|| {
                    format!(
                        "Another file already exists at {}. Move it before installing the Anarlog CLI.",
                        status.install_path
                    )
                }));
            }
            CliState::Conflict | CliState::Installed | CliState::Shadowed | CliState::Missing => {}
        }
        #[cfg(target_os = "windows")]
        {
            let install_path = self.install_path();
            let backup_path =
                windows_copy_replace_keeping_backup(&self.bundled_cli, &install_path)?;
            windows_cli::add_to_user_path(&install_path)?;
            Ok(CliReplaceOutcome {
                status: self.cli_status(),
                backup_path,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(CliReplaceOutcome {
                status: self.install_cli()?,
                backup_path: None,
            })
        }
    }

    pub fn uninstall_cli(&self) -> Result<CliStatus, String> {
        let install_path = self.install_path();
        #[cfg(target_os = "windows")]
        {
            windows_uninstall_with(
                &install_path,
                &self.bundled_cli,
                windows_cli::remove_from_user_path,
            )?;
            return Ok(self.cli_status());
        }
        #[cfg(unix)]
        {
            let managed = self.managed_path();
            match std::fs::symlink_metadata(&install_path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let target = std::fs::read_link(&install_path).map_err(|error| {
                        format!(
                            "Failed to inspect the installed command at {}: {error}",
                            install_path.display()
                        )
                    })?;
                    if replaceable_target(&target, &managed) {
                        std::fs::remove_file(&install_path).map_err(|error| {
                            format!(
                                "Could not remove the command at {}: {error}",
                                install_path.display()
                            )
                        })?;
                    }
                }
                Ok(_) => {
                    return Err(format!(
                        "Refusing to remove unmanaged file at {}.",
                        install_path.display()
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "Failed to inspect {}: {error}",
                        install_path.display()
                    ));
                }
            }
            Ok(self.cli_status())
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            let _ = install_path;
            Ok(self.cli_status())
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn managed_path(&self) -> PathBuf {
        self.home
            .join(".local/bin/.anarlog-cli")
            .join(self.command_name)
            .join(self.version)
    }

    pub fn skill_agents(&self) -> Vec<SkillAgentStatus> {
        SkillAgent::ALL
            .into_iter()
            .map(|agent| self.skill_status(agent))
            .collect()
    }

    pub fn install_skill(&self, agent: SkillAgent) -> Result<SkillAgentStatus, String> {
        if !agent.config_dir(&self.home).is_dir() {
            return Err(format!(
                "{} was not found on this machine.",
                agent.display_name()
            ));
        }
        let directory = agent.skill_dir(&self.home);
        for (relative, content) in SKILL_FILES {
            let target = directory.join(relative);
            let parent = target
                .parent()
                .ok_or_else(|| "The skill install path is invalid.".to_string())?;
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
            std::fs::write(&target, content)
                .map_err(|error| format!("Could not write {}: {error}", target.display()))?;
        }
        Ok(self.skill_status(agent))
    }

    fn skill_status(&self, agent: SkillAgent) -> SkillAgentStatus {
        SkillAgentStatus {
            agent,
            detected: agent.config_dir(&self.home).is_dir(),
            installed: agent.skill_dir(&self.home).join("SKILL.md").is_file(),
        }
    }
}

/// `buildMcpConfiguration`: the client entry that runs `<command> mcp`, in shipping's key order.
pub fn mcp_configuration(command: &str) -> String {
    #[derive(Serialize)]
    struct Config<'a> {
        #[serde(rename = "mcpServers")]
        servers: Servers<'a>,
    }
    #[derive(Serialize)]
    struct Servers<'a> {
        anarlog: Server<'a>,
    }
    #[derive(Serialize)]
    struct Server<'a> {
        command: &'a str,
        args: [&'a str; 1],
    }
    serde_json::to_string_pretty(&Config {
        servers: Servers {
            anarlog: Server {
                command,
                args: ["mcp"],
            },
        },
    })
    .unwrap_or_default()
}

#[cfg(not(target_os = "windows"))]
fn details(state: CliState, install_path: &Path) -> Option<String> {
    let path = install_path.display();
    match state {
        CliState::Installed | CliState::Shadowed => {
            Some(format!("Installed at {path} and managed by Anarlog."))
        }
        CliState::Missing => Some(format!("Install the command at {path}.")),
        CliState::Conflict => Some(format!("Another file already exists at {path}.")),
        CliState::Unsupported | CliState::ResourceMissing => None,
    }
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_MANAGED_BY: &str = "anarlog";

#[cfg(any(target_os = "windows", test))]
#[derive(serde::Serialize, serde::Deserialize)]
struct WindowsCliManifest {
    managed_by: String,
    sha256: String,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowsPathValue {
    raw: String,
    expandable: bool,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum WindowsPathLookup {
    Ready,
    NotOnPath,
    ShadowedBy(PathBuf),
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum WindowsCliCheck {
    Installed,
    Shadowed(String),
    Missing,
    UnmanagedFile(String),
    Conflict(String),
}

#[cfg(any(target_os = "windows", test))]
fn windows_install_path(data_local_dir: &Path, command_name: &str) -> PathBuf {
    data_local_dir
        .join("Anarlog")
        .join("bin")
        .join(format!("{command_name}.exe"))
}

#[cfg(any(target_os = "windows", test))]
fn windows_manifest_path(install_path: &Path) -> PathBuf {
    let stem = install_path
        .file_stem()
        .or_else(|| install_path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "anarlog".to_owned());
    install_path.with_file_name(format!(".{stem}.managed.json"))
}

#[cfg(any(target_os = "windows", test))]
fn file_sha256(path: &Path) -> Result<String, String> {
    use std::io::Read;

    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Returns true only when `file_path` is proven to be Anarlog-managed: either its SHA-256
/// matches `manifest_path`, or (for legacy pre-manifest installs) its bytes match `bundled_cli`.
#[cfg(any(target_os = "windows", test))]
fn is_windows_managed_file(
    file_path: &Path,
    manifest_path: &Path,
    bundled_cli: &Path,
) -> Result<bool, String> {
    let installed_hash = file_sha256(file_path)?;
    if let Ok(bytes) = std::fs::read(manifest_path)
        && let Ok(manifest) = serde_json::from_slice::<WindowsCliManifest>(&bytes)
        && manifest.managed_by == WINDOWS_MANAGED_BY
        && manifest.sha256.eq_ignore_ascii_case(&installed_hash)
    {
        return Ok(true);
    }
    if bundled_cli.is_file()
        && let Ok(bundled_hash) = file_sha256(bundled_cli)
        && bundled_hash == installed_hash
    {
        return Ok(true);
    }
    Ok(false)
}

#[cfg(any(target_os = "windows", test))]
fn is_windows_managed(install_path: &Path, bundled_cli: &Path) -> Result<bool, String> {
    is_windows_managed_file(
        install_path,
        &windows_manifest_path(install_path),
        bundled_cli,
    )
}

#[cfg(any(target_os = "windows", test))]
fn windows_details(state: CliState, install_path: &Path) -> Option<String> {
    let path = install_path.display();
    match state {
        CliState::Installed | CliState::Shadowed => Some(format!(
            "Installed at {path} and available in new terminals."
        )),
        CliState::Missing => Some(format!(
            "Install the command at {path} and add it to your user PATH."
        )),
        CliState::Conflict => Some(format!("Another file already exists at {path}.")),
        CliState::Unsupported | CliState::ResourceMissing => None,
    }
}

#[cfg(any(target_os = "windows", test))]
fn classify_windows_with(
    install_path: &Path,
    bundled_cli: &Path,
    inspect_path: impl FnOnce(&Path) -> Result<WindowsPathLookup, String>,
) -> Result<WindowsCliCheck, String> {
    match std::fs::symlink_metadata(install_path) {
        Ok(metadata) if metadata.is_file() => {
            if !is_windows_managed(install_path, bundled_cli)? {
                return Ok(WindowsCliCheck::UnmanagedFile(format!(
                    "An existing file at {} is not managed by this Anarlog build (for example, an older CLI install). Replace it to upgrade while keeping the existing file as a backup.",
                    install_path.display()
                )));
            }
            match inspect_path(install_path) {
                Ok(WindowsPathLookup::Ready) => Ok(WindowsCliCheck::Installed),
                Ok(WindowsPathLookup::NotOnPath) => Ok(WindowsCliCheck::Missing),
                Ok(WindowsPathLookup::ShadowedBy(shadow)) => {
                    let exe_name = install_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "anarlog.exe".to_owned());
                    Ok(WindowsCliCheck::Shadowed(format!(
                        "Another {exe_name} at {} appears earlier on PATH than {}. Remove or reorder it, or run {} directly.",
                        shadow.display(),
                        install_path.display(),
                        install_path.display()
                    )))
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to check Windows CLI user PATH");
                    Ok(WindowsCliCheck::Missing)
                }
            }
        }
        Ok(_) => Ok(WindowsCliCheck::Conflict(format!(
            "Another file already exists at {}.",
            install_path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WindowsCliCheck::Missing),
        Err(error) => Err(format!(
            "Failed to inspect {}: {error}",
            install_path.display()
        )),
    }
}

#[cfg(target_os = "windows")]
fn classify_windows(install_path: &Path, bundled_cli: &Path) -> Result<WindowsCliCheck, String> {
    classify_windows_with(install_path, bundled_cli, windows_cli::inspect_path)
}

/// Atomically moves `from` to `to` ONLY when `to` does not already exist.
#[cfg(target_os = "windows")]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lpexistingfilename: *const u16,
            lpnewfilename: *const u16,
            dwflags: u32,
        ) -> i32;
    }

    let from_wide: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_wide: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // `dwflags = 0` omits `MOVEFILE_REPLACE_EXISTING`, so Windows fails with
    // `ERROR_ALREADY_EXISTS` if another file appeared at `to`.
    // SAFETY: Both pointers reference valid null-terminated UTF-16 buffers for this call.
    let ok = unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Atomically moves `from` to `to` ONLY when `to` does not already exist.
#[cfg(all(not(target_os = "windows"), test))]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
fn allocate_unique_sibling_path(
    install_path: &Path,
    prefix: &str,
    move_source: &Path,
) -> Result<PathBuf, String> {
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    for attempt in 0u32..1000 {
        let candidate_name = if attempt == 0 {
            format!("{prefix}-{timestamp}")
        } else {
            format!("{prefix}-{timestamp}-{attempt}")
        };
        let candidate = install_path.with_file_name(candidate_name);
        match rename_no_replace(move_source, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Could not move the existing CLI aside to {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "Could not allocate a unique backup path next to {}.",
        install_path.display()
    ))
}

#[cfg(any(target_os = "windows", test))]
fn move_aside_to_unique_backup(install_path: &Path) -> Result<PathBuf, String> {
    let file_name = install_path
        .file_name()
        .ok_or_else(|| "The CLI install path is invalid.".to_string())?
        .to_string_lossy();
    allocate_unique_sibling_path(install_path, &format!("{file_name}.bak"), install_path)
}

#[cfg(any(target_os = "windows", test))]
#[derive(serde::Serialize, serde::Deserialize)]
struct TrackedStaleBackup {
    file_name: String,
    sha256: String,
}

#[cfg(any(target_os = "windows", test))]
fn windows_stale_backups_path(install_path: &Path) -> Option<PathBuf> {
    let file_name = install_path.file_name()?.to_string_lossy();
    Some(install_path.with_file_name(format!(".{file_name}.stale-backups.json")))
}

#[cfg(any(target_os = "windows", test))]
fn read_tracked_stale_backups(tracker_path: &Path) -> Vec<TrackedStaleBackup> {
    std::fs::read(tracker_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(any(target_os = "windows", test))]
fn write_tracked_stale_backups(tracker_path: &Path, entries: &[TrackedStaleBackup]) {
    if entries.is_empty() {
        let _ = std::fs::remove_file(tracker_path);
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(entries) {
        let _ = std::fs::write(tracker_path, bytes);
    }
}

#[cfg(any(target_os = "windows", test))]
fn record_stale_managed_backup(install_path: &Path, backup_path: &Path, sha256: String) {
    let (Some(tracker_path), Some(backup_name)) = (
        windows_stale_backups_path(install_path),
        backup_path.file_name(),
    ) else {
        return;
    };
    let backup_name = backup_name.to_string_lossy().into_owned();
    let mut entries = read_tracked_stale_backups(&tracker_path);
    if !entries.iter().any(|entry| entry.file_name == backup_name) {
        entries.push(TrackedStaleBackup {
            file_name: backup_name,
            sha256,
        });
        write_tracked_stale_backups(&tracker_path, &entries);
    }
}

#[cfg(any(target_os = "windows", test))]
fn is_single_normal_filename(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

#[cfg(any(target_os = "windows", test))]
fn cleanup_stale_managed_backups(install_path: &Path) {
    let (Some(dir), Some(tracker_path)) = (
        install_path.parent(),
        windows_stale_backups_path(install_path),
    ) else {
        return;
    };
    let entries = read_tracked_stale_backups(&tracker_path);
    if entries.is_empty() {
        return;
    }
    let mut remaining = Vec::new();
    for entry in entries {
        if !is_single_normal_filename(&entry.file_name) {
            continue;
        }
        let candidate = dir.join(&entry.file_name);
        let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(actual_hash) = file_sha256(&candidate) else {
            remaining.push(entry);
            continue;
        };
        if !actual_hash.eq_ignore_ascii_case(&entry.sha256) {
            continue;
        }
        match std::fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => remaining.push(entry),
        }
    }
    write_tracked_stale_backups(&tracker_path, &remaining);
}

#[cfg(any(target_os = "windows", test))]
fn windows_copy_replace_impl(
    resource_path: &Path,
    install_path: &Path,
    allow_unmanaged_backup: bool,
    before_publish: impl FnOnce(&Path),
) -> Result<Option<PathBuf>, String> {
    enum Existing {
        Absent,
        Managed,
        UnmanagedKeepBackup,
    }

    let existing = match std::fs::symlink_metadata(install_path) {
        Ok(metadata) if metadata.is_file() => {
            if is_windows_managed(install_path, resource_path)? {
                Existing::Managed
            } else if allow_unmanaged_backup {
                Existing::UnmanagedKeepBackup
            } else {
                return Err(format!(
                    "Another file already exists at {}. Move it before installing the Anarlog CLI.",
                    install_path.display()
                ));
            }
        }
        Ok(_) => {
            return Err(format!(
                "Another file already exists at {}. Move it before installing the Anarlog CLI.",
                install_path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Existing::Absent,
        Err(error) => {
            return Err(format!(
                "Failed to inspect {}: {error}",
                install_path.display()
            ));
        }
    };

    let install_dir = install_path
        .parent()
        .ok_or_else(|| "The CLI install directory is invalid.".to_string())?;
    std::fs::create_dir_all(install_dir)
        .map_err(|error| format!("Could not create {}: {error}", install_dir.display()))?;

    let file_name = install_path
        .file_name()
        .ok_or_else(|| "The CLI install path is invalid.".to_string())?;
    let temp_path = install_path.with_file_name(format!(
        ".{}.tmp-{}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    if std::fs::symlink_metadata(&temp_path).is_ok() {
        std::fs::remove_file(&temp_path).map_err(|error| {
            format!(
                "Could not prepare the CLI update at {}: {error}",
                temp_path.display()
            )
        })?;
    }

    std::fs::copy(resource_path, &temp_path).map_err(|error| {
        format!(
            "Could not copy the bundled CLI to {}: {error}",
            temp_path.display()
        )
    })?;
    let sha256 = match file_sha256(&temp_path) {
        Ok(hash) => hash,
        Err(error) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    let manifest_path = windows_manifest_path(install_path);
    let temp_manifest = install_path.with_file_name(format!(
        ".{}.managed.tmp-{}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let manifest_bytes = serde_json::to_vec(&WindowsCliManifest {
        managed_by: WINDOWS_MANAGED_BY.to_owned(),
        sha256,
    })
    .map_err(|error| format!("Could not serialize the CLI manifest: {error}"))?;
    if let Err(error) = std::fs::write(&temp_manifest, manifest_bytes) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!(
            "Could not write the CLI manifest at {}: {error}",
            temp_manifest.display()
        ));
    }

    before_publish(install_path);

    let (moved_aside, keep_backup) = match existing {
        Existing::Absent => (None, false),
        Existing::Managed => {
            // Windows refuses to delete a running executable but still allows renaming it, so the
            // old binary is moved aside before publishing the replacement.
            let pending_prefix = format!(".{}.pending", file_name.to_string_lossy());
            let backup_path =
                match allocate_unique_sibling_path(install_path, &pending_prefix, install_path) {
                    Ok(path) => path,
                    Err(error) => {
                        let _ = std::fs::remove_file(&temp_path);
                        let _ = std::fs::remove_file(&temp_manifest);
                        return Err(error);
                    }
                };
            // Re-verify ownership on the moved-aside file so a concurrent replacement during
            // staging can never be deleted as a managed binary.
            let moved_is_managed =
                is_windows_managed_file(&backup_path, &manifest_path, resource_path)
                    .unwrap_or(false);
            if !moved_is_managed {
                let _ = std::fs::remove_file(&temp_path);
                let _ = std::fs::remove_file(&temp_manifest);
                if rename_no_replace(&backup_path, install_path).is_ok() {
                    return Err(format!(
                        "Another file replaced {} during installation. Move it before installing the Anarlog CLI.",
                        install_path.display()
                    ));
                }
                let preserved = allocate_unique_sibling_path(
                    install_path,
                    &format!("{}.bak", file_name.to_string_lossy()),
                    &backup_path,
                )
                .unwrap_or(backup_path);
                return Err(format!(
                    "Another file replaced {} during installation; it was preserved at {}.",
                    install_path.display(),
                    preserved.display()
                ));
            }
            (Some(backup_path), false)
        }
        Existing::UnmanagedKeepBackup => match move_aside_to_unique_backup(install_path) {
            Ok(backup_path) => (Some(backup_path), true),
            Err(error) => {
                let _ = std::fs::remove_file(&temp_path);
                let _ = std::fs::remove_file(&temp_manifest);
                return Err(error);
            }
        },
    };

    if let Err(error) = rename_no_replace(&temp_path, install_path) {
        let _ = std::fs::remove_file(&temp_path);
        let _ = std::fs::remove_file(&temp_manifest);
        if error.kind() != std::io::ErrorKind::AlreadyExists
            && let Some(backup_path) = &moved_aside
        {
            let _ = rename_no_replace(backup_path, install_path);
        }
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(format!(
                "Another file already exists at {}. Move it before installing the Anarlog CLI.",
                install_path.display()
            ));
        }
        return Err(format!(
            "Could not install the CLI at {}: {error}",
            install_path.display()
        ));
    }

    if let Err(error) = std::fs::rename(&temp_manifest, &manifest_path) {
        let _ = std::fs::remove_file(&temp_manifest);
        let _ = std::fs::remove_file(install_path);
        if let Some(backup_path) = &moved_aside {
            let _ = rename_no_replace(backup_path, install_path);
        }
        return Err(format!(
            "Could not record CLI ownership at {}: {error}",
            manifest_path.display()
        ));
    }

    if keep_backup {
        cleanup_stale_managed_backups(install_path);
        Ok(moved_aside)
    } else {
        if let Some(backup_path) = moved_aside
            && std::fs::remove_file(&backup_path).is_err()
        {
            // Only verified-managed files that could not be removed (e.g. locked by a running MCP
            // process on Windows) are tagged `.old-*` and recorded with their verified hash so
            // later reinstalls sweep only those exact files.
            if let Ok(backup_hash) = file_sha256(&backup_path) {
                let old_prefix = format!(".{}.old", file_name.to_string_lossy());
                let tracked_path =
                    allocate_unique_sibling_path(install_path, &old_prefix, &backup_path)
                        .unwrap_or(backup_path);
                record_stale_managed_backup(install_path, &tracked_path, backup_hash);
            }
        }
        cleanup_stale_managed_backups(install_path);
        Ok(None)
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_copy_replace(resource_path: &Path, install_path: &Path) -> Result<(), String> {
    windows_copy_replace_impl(resource_path, install_path, false, |_| ()).map(|_| ())
}

#[cfg(any(target_os = "windows", test))]
fn windows_copy_replace_keeping_backup(
    resource_path: &Path,
    install_path: &Path,
) -> Result<Option<PathBuf>, String> {
    windows_copy_replace_impl(resource_path, install_path, true, |_| ())
}

#[cfg(any(target_os = "windows", test))]
fn has_other_cli_in_dir(install_path: &Path) -> Result<bool, String> {
    let Some(dir) = install_path.parent() else {
        return Ok(false);
    };
    let own_name = install_path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!("Failed to inspect {}: {error}", dir.display()));
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name != own_name && name.ends_with(".exe") {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(any(target_os = "windows", test))]
fn windows_uninstall_with(
    install_path: &Path,
    bundled_cli: &Path,
    remove_from_path: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let manifest_path = windows_manifest_path(install_path);
    match std::fs::symlink_metadata(install_path) {
        Ok(metadata) if metadata.is_file() => {
            if !is_windows_managed(install_path, bundled_cli)? {
                return Err(format!(
                    "Refusing to remove unmanaged file at {}.",
                    install_path.display()
                ));
            }
            std::fs::remove_file(install_path).map_err(|error| {
                format!(
                    "Could not remove the CLI at {}: {error}",
                    install_path.display()
                )
            })?;
            let _ = std::fs::remove_file(&manifest_path);
        }
        Ok(_) => {
            return Err(format!(
                "Refusing to remove non-file entry at {}.",
                install_path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&manifest_path);
        }
        Err(error) => {
            return Err(format!(
                "Failed to inspect {}: {error}",
                install_path.display()
            ));
        }
    }
    cleanup_stale_managed_backups(install_path);
    if has_other_cli_in_dir(install_path)? {
        return Ok(());
    }
    remove_from_path(install_path)
}

#[cfg(any(target_os = "windows", test))]
fn normalize_windows_path_entry(entry: &str) -> String {
    entry
        .trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/'])
        .to_string()
}

/// Preserves drive-root separators (e.g. `D:\`) when probing for an executable on PATH so
/// joining `exe_name` probes `D:\anarlog.exe` instead of drive-relative `D:anarlog.exe`.
#[cfg(any(target_os = "windows", test))]
fn windows_probe_dir(expanded: &str) -> Option<String> {
    let trimmed = expanded.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches(['\\', '/']);
    if stripped.is_empty() {
        return Some(if trimmed.starts_with('/') {
            "/".into()
        } else {
            r"\".into()
        });
    }
    let bytes = stripped.as_bytes();
    if bytes.len() == 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && trimmed.len() > stripped.len()
    {
        let sep = if trimmed.as_bytes()[2] == b'/' {
            '/'
        } else {
            '\\'
        };
        return Some(format!("{stripped}{sep}"));
    }
    Some(stripped.to_owned())
}

#[cfg(any(target_os = "windows", test))]
fn resolve_windows_env_with(
    name: &str,
    user: &impl Fn(&str) -> Option<WindowsPathValue>,
    system: &impl Fn(&str) -> Option<WindowsPathValue>,
    process: &impl Fn(&str) -> Option<String>,
    depth: usize,
) -> Option<String> {
    if depth > 8 {
        return None;
    }
    if let Some(value) = user(name).or_else(|| system(name)) {
        return Some(if value.expandable {
            expand_windows_env_with(&value.raw, |nested| {
                resolve_windows_env_with(nested, user, system, process, depth + 1)
            })
        } else {
            value.raw
        });
    }
    process(name)
}

#[cfg(any(target_os = "windows", test))]
fn expand_windows_env_with(input: &str, mut lookup: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'%')
        {
            let end = i + 1 + rel_end;
            let name = &input[i + 1..end];
            if !name.is_empty()
                && let Some(value) = lookup(name)
            {
                out.push_str(&value);
                i = end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(any(target_os = "windows", test))]
fn expand_windows_entry(
    entry: &str,
    expandable: bool,
    lookup: &mut impl FnMut(&str) -> Option<String>,
) -> String {
    if expandable {
        expand_windows_env_with(entry, lookup)
    } else {
        entry.to_owned()
    }
}

#[cfg(any(target_os = "windows", test))]
fn path_list_contains_with(
    path: &WindowsPathValue,
    expected: &Path,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> bool {
    let expected = normalize_windows_path_entry(&expected.to_string_lossy());
    path.raw.split(';').any(|entry| {
        let expanded = expand_windows_entry(entry, path.expandable, &mut lookup);
        normalize_windows_path_entry(&expanded).eq_ignore_ascii_case(&expected)
    })
}

#[cfg(any(target_os = "windows", test))]
fn append_to_path_list_with(
    path: &WindowsPathValue,
    install_dir: &Path,
    lookup: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    if path_list_contains_with(path, install_dir, lookup) {
        return None;
    }
    Some(if path.raw.trim().is_empty() {
        install_dir.display().to_string()
    } else {
        format!(
            "{};{}",
            path.raw.trim_end_matches(';'),
            install_dir.display()
        )
    })
}

#[cfg(any(target_os = "windows", test))]
fn remove_from_path_list_with(
    path: &WindowsPathValue,
    install_dir: &Path,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    if !path_list_contains_with(path, install_dir, &mut lookup) {
        return None;
    }
    let expected = normalize_windows_path_entry(&install_dir.to_string_lossy());
    let remaining: Vec<&str> = path
        .raw
        .split(';')
        .filter(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return false;
            }
            let expanded = expand_windows_entry(trimmed, path.expandable, &mut lookup);
            !normalize_windows_path_entry(&expanded).eq_ignore_ascii_case(&expected)
        })
        .collect();
    Some(remaining.join(";"))
}

#[cfg(any(target_os = "windows", test))]
fn inspect_windows_path_with(
    system_path: Option<&WindowsPathValue>,
    user_path: &WindowsPathValue,
    install_path: &Path,
    mut lookup: impl FnMut(&str) -> Option<String>,
    mut has_executable: impl FnMut(&Path) -> bool,
) -> Result<WindowsPathLookup, String> {
    let install_dir = install_path
        .parent()
        .ok_or_else(|| "The CLI install directory is invalid.".to_string())?;
    let exe_name = install_path
        .file_name()
        .ok_or_else(|| "The CLI install path is invalid.".to_string())?;
    let on_path = path_list_contains_with(user_path, install_dir, &mut lookup)
        || system_path.is_some_and(|sys| path_list_contains_with(sys, install_dir, &mut lookup));
    if !on_path {
        return Ok(WindowsPathLookup::NotOnPath);
    }

    let expected_dir = normalize_windows_path_entry(&install_dir.to_string_lossy());
    for source in system_path.into_iter().chain(std::iter::once(user_path)) {
        for entry in source.raw.split(';') {
            let expanded = expand_windows_entry(entry, source.expandable, &mut lookup);
            let Some(probe_dir) = windows_probe_dir(&expanded) else {
                continue;
            };
            let normalized = normalize_windows_path_entry(&expanded);
            if !normalized.is_empty() && normalized.eq_ignore_ascii_case(&expected_dir) {
                return Ok(WindowsPathLookup::Ready);
            }
            let candidate = Path::new(&probe_dir).join(exe_name);
            if has_executable(&candidate) {
                return Ok(WindowsPathLookup::ShadowedBy(candidate));
            }
        }
    }
    Ok(WindowsPathLookup::Ready)
}

#[cfg(target_os = "windows")]
mod windows_cli {
    use std::path::Path;

    use super::{
        WindowsPathLookup, WindowsPathValue, append_to_path_list_with, inspect_windows_path_with,
        remove_from_path_list_with, resolve_windows_env_with,
    };

    const SYSTEM_ENVIRONMENT_KEY: &str =
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

    fn is_not_found(hresult: i32) -> bool {
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
        use windows::core::HRESULT;

        hresult == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0).0
            || hresult == HRESULT::from_win32(ERROR_PATH_NOT_FOUND.0).0
    }

    fn read_env_value(key: &windows_registry::Key, name: &str) -> Option<WindowsPathValue> {
        let value = key.get_value(name).ok()?;
        let expandable = value.ty() == windows_registry::Type::ExpandString;
        let raw = String::try_from(value).ok()?;
        Some(WindowsPathValue { raw, expandable })
    }

    fn lookup_persisted_env(
        user_env: Option<&windows_registry::Key>,
        system_env: Option<&windows_registry::Key>,
        name: &str,
    ) -> Option<String> {
        resolve_windows_env_with(
            name,
            &|var| user_env.and_then(|key| read_env_value(key, var)),
            &|var| system_env.and_then(|key| read_env_value(key, var)),
            &|var| {
                std::env::vars()
                    .find(|(key, _)| key.eq_ignore_ascii_case(var))
                    .map(|(_, value)| value)
            },
            0,
        )
    }

    // Treating an unreadable Path as empty would let the caller overwrite the user PATH
    // with only the install directory, so only a genuinely absent value reads as empty.
    fn read_path_value(environment: &windows_registry::Key) -> Result<WindowsPathValue, String> {
        let value = match environment.get_value("Path") {
            Ok(value) => value,
            Err(error) if is_not_found(error.code().0) => {
                return Ok(WindowsPathValue {
                    raw: String::new(),
                    expandable: false,
                });
            }
            Err(error) => return Err(format!("Could not read PATH: {error}")),
        };
        let expandable = value.ty() == windows_registry::Type::ExpandString;
        let raw =
            String::try_from(value).map_err(|error| format!("Could not read PATH: {error}"))?;
        Ok(WindowsPathValue { raw, expandable })
    }

    fn write_user_path(
        environment: &windows_registry::Key,
        updated: &str,
        expandable: bool,
    ) -> Result<(), String> {
        if expandable {
            environment
                .set_expand_string("Path", updated)
                .map_err(|error| format!("Could not update the user PATH: {error}"))
        } else {
            environment
                .set_string("Path", updated)
                .map_err(|error| format!("Could not update the user PATH: {error}"))
        }
    }

    pub(super) fn inspect_path(install_path: &Path) -> Result<WindowsPathLookup, String> {
        let system_env = windows_registry::LOCAL_MACHINE
            .open(SYSTEM_ENVIRONMENT_KEY)
            .ok();
        let system_path = system_env
            .as_ref()
            .and_then(|key| read_path_value(key).ok());
        let user_env = match windows_registry::CURRENT_USER.open("Environment") {
            Ok(environment) => Some(environment),
            Err(error) if is_not_found(error.code().0) => None,
            Err(error) => return Err(format!("Could not read the user environment: {error}")),
        };
        let user_path = match &user_env {
            Some(environment) => read_path_value(environment)?,
            None => WindowsPathValue {
                raw: String::new(),
                expandable: false,
            },
        };
        inspect_windows_path_with(
            system_path.as_ref(),
            &user_path,
            install_path,
            |name| lookup_persisted_env(user_env.as_ref(), system_env.as_ref(), name),
            |candidate| candidate.is_file(),
        )
    }

    pub(super) fn add_to_user_path(install_path: &Path) -> Result<(), String> {
        let install_dir = install_path
            .parent()
            .ok_or_else(|| "The CLI install directory is invalid.".to_string())?;
        let system_env = windows_registry::LOCAL_MACHINE
            .open(SYSTEM_ENVIRONMENT_KEY)
            .ok();
        let environment = windows_registry::CURRENT_USER
            .create("Environment")
            .map_err(|error| format!("Could not open the user environment: {error}"))?;
        let path = read_path_value(&environment)?;
        let Some(updated) = append_to_path_list_with(&path, install_dir, |name| {
            lookup_persisted_env(Some(&environment), system_env.as_ref(), name)
        }) else {
            return Ok(());
        };
        write_user_path(&environment, &updated, path.expandable)?;
        notify_environment_changed();
        Ok(())
    }

    pub(super) fn remove_from_user_path(install_path: &Path) -> Result<(), String> {
        let install_dir = install_path
            .parent()
            .ok_or_else(|| "The CLI install directory is invalid.".to_string())?;
        let system_env = windows_registry::LOCAL_MACHINE
            .open(SYSTEM_ENVIRONMENT_KEY)
            .ok();
        let environment = match windows_registry::CURRENT_USER
            .options()
            .read()
            .write()
            .open("Environment")
        {
            Ok(environment) => environment,
            Err(error) if is_not_found(error.code().0) => return Ok(()),
            Err(error) => {
                return Err(format!(
                    "Could not open the user environment for writing: {error}"
                ));
            }
        };
        let path = read_path_value(&environment)?;
        let Some(updated) = remove_from_path_list_with(&path, install_dir, |name| {
            lookup_persisted_env(Some(&environment), system_env.as_ref(), name)
        }) else {
            return Ok(());
        };
        write_user_path(&environment, &updated, path.expandable)?;
        notify_environment_changed();
        Ok(())
    }

    fn notify_environment_changed() {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{
                HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
            },
        };

        // SAFETY: Broadcasts a standard null-terminated UTF-16 "Environment" change notice.
        unsafe {
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(windows::core::w!("Environment").as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                5_000,
                None,
            );
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn classify(install_path: &Path, managed_path: &Path) -> Result<CliState, String> {
    let metadata = match std::fs::symlink_metadata(install_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CliState::Missing);
        }
        Err(error) => {
            return Err(format!(
                "Failed to inspect {}: {error}",
                install_path.display()
            ));
        }
    };
    if !metadata.file_type().is_symlink() {
        return Ok(CliState::Conflict);
    }
    let target = std::fs::read_link(install_path).map_err(|error| {
        format!(
            "Failed to inspect the installed command at {}: {error}",
            install_path.display()
        )
    })?;
    if !replaceable_target(&target, managed_path) {
        return Ok(CliState::Conflict);
    }
    if target != managed_path {
        return Ok(CliState::Missing);
    }
    let managed = match std::fs::symlink_metadata(managed_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CliState::Missing);
        }
        Err(error) => {
            return Err(format!(
                "Failed to resolve the managed CLI at {}: {error}",
                managed_path.display()
            ));
        }
    };
    if !managed.file_type().is_file() || !executable(&managed) {
        return Ok(CliState::Missing);
    }
    Ok(CliState::Installed)
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o100 != 0
}

#[cfg(not(any(unix, target_os = "windows")))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Another Anarlog version's managed binary, or (macOS) a CLI inside an Anarlog app bundle.
#[cfg(not(target_os = "windows"))]
fn replaceable_target(target: &Path, managed_path: &Path) -> bool {
    if managed_path
        .parent()
        .is_some_and(|directory| target.parent() == Some(directory))
    {
        return true;
    }
    cfg!(target_os = "macos") && legacy_app_target(target)
}

#[cfg(not(target_os = "windows"))]
fn legacy_app_target(target: &Path) -> bool {
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_owned)
    };
    if !matches!(
        name(Some(target)).as_deref(),
        Some(
            "anarlog-cli" | "anarlog-cli-aarch64-apple-darwin" | "anarlog-cli-x86_64-apple-darwin"
        )
    ) {
        return false;
    }
    let parent = target.parent();
    let contents = match name(parent).as_deref() {
        Some("MacOS" | "Resources") => parent.and_then(Path::parent),
        Some("cli") => parent
            .and_then(Path::parent)
            .filter(|path| name(Some(path)).as_deref() == Some("Resources"))
            .and_then(Path::parent),
        _ => None,
    };
    let app = contents
        .filter(|path| name(Some(path)).as_deref() == Some("Contents"))
        .and_then(Path::parent);
    matches!(
        name(app).as_deref(),
        Some("Anarlog.app" | "Anarlog Staging.app" | "Anarlog Dev.app")
    )
}

#[cfg(unix)]
fn temporary(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or_else(|| "The CLI install path is invalid.".to_string())?;
    let temp = path.with_file_name(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    if std::fs::symlink_metadata(&temp).is_ok() {
        std::fs::remove_file(&temp).map_err(|error| {
            format!(
                "Could not prepare the CLI update at {}: {error}",
                temp.display()
            )
        })?;
    }
    Ok(temp)
}

#[cfg(unix)]
fn install_managed(resource: &Path, managed: &Path, install: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let directory = managed
        .parent()
        .ok_or_else(|| "The managed CLI directory is invalid.".to_string())?;
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;
    let temp = temporary(managed)?;
    std::fs::copy(resource, &temp).map_err(|error| {
        format!(
            "Could not copy the bundled CLI to {}: {error}",
            temp.display()
        )
    })?;
    let result = std::fs::metadata(&temp)
        .and_then(|metadata| {
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o100);
            std::fs::set_permissions(&temp, permissions)
        })
        .map_err(|error| {
            format!(
                "Could not make the CLI executable at {}: {error}",
                temp.display()
            )
        })
        .and_then(|()| {
            std::fs::rename(&temp, managed).map_err(|error| {
                format!(
                    "Could not install the managed CLI at {}: {error}",
                    managed.display()
                )
            })
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;

    let directory = install
        .parent()
        .ok_or_else(|| "The CLI install directory is invalid.".to_string())?;
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;
    let temp = temporary(install)?;
    std::os::unix::fs::symlink(managed, &temp).map_err(|error| {
        format!(
            "Could not prepare the command at {}: {error}",
            temp.display()
        )
    })?;
    // Re-checked right before replacing it, in case something else appeared meanwhile.
    let replaceable = match std::fs::symlink_metadata(install) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Ok(metadata) if metadata.file_type().is_symlink() => {
            std::fs::read_link(install).is_ok_and(|target| replaceable_target(&target, managed))
        }
        _ => false,
    };
    let result = if replaceable {
        std::fs::rename(&temp, install).map_err(|error| {
            format!(
                "Could not install the command at {}: {error}",
                install.display()
            )
        })
    } else {
        Err(format!(
            "Another file already exists at {}.",
            install.display()
        ))
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(not(any(unix, target_os = "windows")))]
fn install_managed(_: &Path, _: &Path, _: &Path) -> Result<(), String> {
    Err("Bundled CLI installation is not yet available on this platform.".into())
}

/// The published `skills/anarlog` package, embedded so installs match this build.
const SKILL_FILES: &[(&str, &str)] = &[
    (
        "SKILL.md",
        include_str!("../../../../../skills/anarlog/SKILL.md"),
    ),
    (
        "references/cli.md",
        include_str!("../../../../../skills/anarlog/references/cli.md"),
    ),
    (
        "references/errors.md",
        include_str!("../../../../../skills/anarlog/references/errors.md"),
    ),
    (
        "references/mcp.md",
        include_str!("../../../../../skills/anarlog/references/mcp.md"),
    ),
    (
        "references/setup.md",
        include_str!("../../../../../skills/anarlog/references/setup.md"),
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillAgent {
    ClaudeCode,
    Codex,
    Cursor,
    Opencode,
}

impl SkillAgent {
    pub const ALL: [Self; 4] = [Self::ClaudeCode, Self::Codex, Self::Cursor, Self::Opencode];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::Opencode => "OpenCode",
        }
    }

    /// The agent's config directory doubles as its detection signal.
    fn config_dir(self, home: &Path) -> PathBuf {
        match self {
            Self::ClaudeCode => home.join(".claude"),
            Self::Codex => home.join(".codex"),
            Self::Cursor => home.join(".cursor"),
            Self::Opencode => std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("opencode"),
        }
    }

    fn skill_dir(self, home: &Path) -> PathBuf {
        self.config_dir(home).join("skills/anarlog")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillAgentStatus {
    pub agent: SkillAgent,
    pub detected: bool,
    pub installed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(home: &Path) -> DeveloperTools {
        let bundled = home.join("resources/anarlog");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&bundled, b"fixture-cli").unwrap();
        DeveloperTools {
            bundled_cli: bundled,
            home: home.into(),
            command_name: "anarlog",
            version: "2.0.0",
        }
    }

    #[cfg(unix)]
    #[test]
    fn cli_install_replaces_older_managed_versions_but_never_a_user_file() {
        let home = tempfile::tempdir().unwrap();
        let tools = tools(home.path());
        let install = tools.install_path();
        // An older app version's managed link is upgraded in place.
        let old = home.path().join(".local/bin/.anarlog-cli/anarlog/1.0.0");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"old").unwrap();
        std::os::unix::fs::symlink(&old, &install).unwrap();
        assert_eq!(tools.cli_status().state, CliState::Missing);
        let status = tools.install_cli().unwrap();
        assert_eq!(status.state, CliState::Installed);
        assert_eq!(std::fs::read(&install).unwrap(), b"fixture-cli");
        assert!(mcp_configuration(&status.install_path).contains(&status.install_path));
        let uninstalled = tools.uninstall_cli().unwrap();
        assert_eq!(uninstalled.state, CliState::Missing);
        assert!(std::fs::symlink_metadata(&install).is_err());

        std::fs::write(&install, b"user binary").unwrap();
        assert_eq!(tools.cli_status().state, CliState::Conflict);
        assert!(tools.install_cli().is_err());
        assert!(tools.uninstall_cli().is_err());
        assert_eq!(std::fs::read(&install).unwrap(), b"user binary");
    }

    #[test]
    fn skills_install_only_into_detected_agents_and_refresh_stale_files() {
        let home = tempfile::tempdir().unwrap();
        let tools = tools(home.path());
        assert!(tools.install_skill(SkillAgent::Codex).is_err());
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        let skill = home.path().join(".codex/skills/anarlog/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "outdated").unwrap();
        let status = tools.install_skill(SkillAgent::Codex).unwrap();
        assert!(status.detected && status.installed);
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), SKILL_FILES[0].1);
    }

    #[test]
    fn windows_cli_verifies_ownership_expands_path_and_detects_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("anarlog-cli.exe");
        std::fs::write(&bundled, b"cli-v1").unwrap();
        let install = windows_install_path(dir.path(), "anarlog");
        assert!(install.ends_with(Path::new("Anarlog").join("bin").join("anarlog.exe")));

        assert_eq!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::NotOnPath))
                .unwrap(),
            WindowsCliCheck::Missing
        );
        windows_copy_replace(&bundled, &install).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"cli-v1");
        // Present managed binary without PATH entry stays Missing so Install repairs PATH.
        assert_eq!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::NotOnPath))
                .unwrap(),
            WindowsCliCheck::Missing
        );
        assert_eq!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::Ready)).unwrap(),
            WindowsCliCheck::Installed
        );
        assert!(
            windows_details(CliState::Installed, &install)
                .unwrap()
                .contains("new terminals")
        );

        // Managed copy upgrades cleanly when bundled binary changes.
        std::fs::write(&bundled, b"cli-v2").unwrap();
        windows_copy_replace(&bundled, &install).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"cli-v2");

        // Unrecognized user file at the install path is UnmanagedFile (Conflict) and never
        // silently overwritten or removed.
        std::fs::write(&install, b"user-self-built-cli").unwrap();
        assert!(matches!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::Ready)).unwrap(),
            WindowsCliCheck::UnmanagedFile(_)
        ));
        assert!(windows_copy_replace(&bundled, &install).is_err());
        assert!(windows_uninstall_with(&install, &bundled, |_| Ok(())).is_err());
        assert_eq!(std::fs::read(&install).unwrap(), b"user-self-built-cli");

        // Explicit non-destructive replacement for a manifest-free legacy binary whose bytes
        // differ from the current bundle moves the old binary aside to a kept backup and publishes
        // the managed binary + sidecar manifest.
        let _ = std::fs::remove_file(windows_manifest_path(&install));
        std::fs::write(&install, b"shipping-tauri-cli-v0").unwrap();
        assert!(matches!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::Ready)).unwrap(),
            WindowsCliCheck::UnmanagedFile(_)
        ));
        assert!(windows_copy_replace(&bundled, &install).is_err());
        let backup = windows_copy_replace_keeping_backup(&bundled, &install)
            .unwrap()
            .expect("unmanaged file must be preserved at a backup path");
        assert!(backup.exists(), "kept backup must never be deleted");
        assert_eq!(std::fs::read(&backup).unwrap(), b"shipping-tauri-cli-v0");
        assert_eq!(std::fs::read(&install).unwrap(), b"cli-v2");
        assert_eq!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::Ready)).unwrap(),
            WindowsCliCheck::Installed
        );

        // Legacy Anarlog install (no manifest, identical bytes to bundled CLI) is recognized.
        let _ = std::fs::remove_file(windows_manifest_path(&install));
        std::fs::write(&install, b"cli-v2").unwrap();
        assert_eq!(
            classify_windows_with(&install, &bundled, |_| Ok(WindowsPathLookup::Ready)).unwrap(),
            WindowsCliCheck::Installed
        );
        windows_uninstall_with(&install, &bundled, |_| Ok(())).unwrap();
        assert!(!install.exists());
        // Missing binary still runs PATH cleanup (allowing retries after registry errors).
        let mut cleaned_path = false;
        windows_uninstall_with(&install, &bundled, |_| {
            cleaned_path = true;
            Ok(())
        })
        .unwrap();
        assert!(cleaned_path);

        // No-replace publish when destination is expected empty: if a user file appears during
        // staging, leave it intact and return a conflict.
        assert!(!install.exists());
        let race_err = windows_copy_replace_impl(&bundled, &install, false, |dest| {
            std::fs::write(dest, b"concurrent-user-binary").unwrap();
        })
        .unwrap_err();
        assert!(race_err.contains("Another file already exists"));
        assert_eq!(std::fs::read(&install).unwrap(), b"concurrent-user-binary");
        std::fs::remove_file(&install).unwrap();

        // REG_EXPAND_SZ entries expand for comparison while preserving original unexpanded text.
        let env_lookup = |name: &str| {
            name.eq_ignore_ascii_case("LOCALAPPDATA")
                .then(|| r"C:\Users\Jane\AppData\Local".to_owned())
        };
        let bin_dir = Path::new(r"C:\Users\Jane\AppData\Local\Anarlog\bin");
        let expandable = WindowsPathValue {
            raw: r"%SystemRoot%\System32;%LOCALAPPDATA%\Anarlog\bin".into(),
            expandable: true,
        };
        assert!(path_list_contains_with(&expandable, bin_dir, env_lookup));
        assert_eq!(
            append_to_path_list_with(&expandable, bin_dir, env_lookup),
            None
        );
        assert_eq!(
            remove_from_path_list_with(&expandable, bin_dir, env_lookup).as_deref(),
            Some(r"%SystemRoot%\System32")
        );
        // Plain REG_SZ does not expand %LOCALAPPDATA%.
        let literal = WindowsPathValue {
            raw: r"C:\Windows\System32;%LOCALAPPDATA%\Anarlog\bin".into(),
            expandable: false,
        };
        assert!(!path_list_contains_with(&literal, bin_dir, env_lookup));
        let added = append_to_path_list_with(
            &WindowsPathValue {
                raw: r"C:\Windows\System32;".into(),
                expandable: false,
            },
            bin_dir,
            env_lookup,
        )
        .unwrap();
        assert_eq!(
            added,
            r"C:\Windows\System32;C:\Users\Jane\AppData\Local\Anarlog\bin"
        );

        // Persisted User env overrides System and process env (supporting newly persisted vars
        // without restarting the app).
        let resolved = resolve_windows_env_with(
            "CLI_BIN",
            &|name| {
                name.eq_ignore_ascii_case("CLI_BIN")
                    .then(|| WindowsPathValue {
                        raw: r"%LOCALAPPDATA%\Anarlog\bin".into(),
                        expandable: true,
                    })
            },
            &|name| {
                name.eq_ignore_ascii_case("CLI_BIN")
                    .then(|| WindowsPathValue {
                        raw: r"C:\SystemTools".into(),
                        expandable: false,
                    })
            },
            &env_lookup,
            0,
        );
        assert_eq!(
            resolved.as_deref(),
            Some(r"C:\Users\Jane\AppData\Local\Anarlog\bin")
        );

        // An earlier PATH directory containing anarlog.exe shadows Anarlog's copy -> Shadowed
        // (keeps managed binary ready for MCP Copy config while warning about PATH order).
        let install_exe = bin_dir.join("anarlog.exe");
        let shadowed = WindowsPathValue {
            raw: r"C:\CustomTools;%LOCALAPPDATA%\Anarlog\bin".into(),
            expandable: true,
        };
        let lookup =
            inspect_windows_path_with(None, &shadowed, &install_exe, env_lookup, |candidate| {
                candidate == Path::new(r"C:\CustomTools").join("anarlog.exe")
            })
            .unwrap();
        assert_eq!(
            lookup,
            WindowsPathLookup::ShadowedBy(Path::new(r"C:\CustomTools").join("anarlog.exe"))
        );

        windows_copy_replace(&bundled, &install).unwrap();
        let shadowed_check =
            classify_windows_with(&install, &bundled, |_| Ok(lookup.clone())).unwrap();
        let WindowsCliCheck::Shadowed(detail) = shadowed_check else {
            panic!("expected shadowing warning, got {shadowed_check:?}");
        };
        assert!(detail.contains("CustomTools"));
        assert!(detail.contains(&install.display().to_string()));
        let shadowed_status = CliStatus {
            supported: true,
            command_name: "anarlog".into(),
            install_path: install.display().to_string(),
            state: CliState::Shadowed,
            details: Some(detail),
            can_replace_with_backup: false,
        };
        assert!(shadowed_status.managed_binary_ready());
        let conflict_status = CliStatus {
            state: CliState::Conflict,
            ..shadowed_status
        };
        assert!(!conflict_status.managed_binary_ready());

        // Drive-root PATH entries like `D:\` keep their root separator when probing for shadows
        // instead of probing drive-relative `D:anarlog.exe`.
        assert_eq!(windows_probe_dir(r"D:\").as_deref(), Some(r"D:\"));
        assert_eq!(windows_probe_dir(r#" "D:\\" "#).as_deref(), Some(r"D:\"));
        let drive_root_path = WindowsPathValue {
            raw: r"D:\;%LOCALAPPDATA%\Anarlog\bin".into(),
            expandable: true,
        };
        let mut probed = Vec::new();
        let drive_lookup =
            inspect_windows_path_with(None, &drive_root_path, &install_exe, env_lookup, |c| {
                probed.push(c.to_path_buf());
                c == Path::new(r"D:\").join("anarlog.exe")
            })
            .unwrap();
        assert_eq!(probed, vec![Path::new(r"D:\").join("anarlog.exe")]);
        assert_eq!(
            drive_lookup,
            WindowsPathLookup::ShadowedBy(Path::new(r"D:\").join("anarlog.exe"))
        );

        // If another process replaces a managed binary during staging, re-verifying the moved-aside
        // file prevents deleting the user's binary and restores it in place.
        let replaced_during_stage = b"user binary swapped in mid-upgrade";
        let swapped_err = windows_copy_replace_impl(&bundled, &install, false, |dst| {
            std::fs::write(dst, replaced_during_stage).unwrap();
        })
        .unwrap_err();
        assert!(swapped_err.contains("Another file replaced"));
        assert_eq!(std::fs::read(&install).unwrap(), replaced_during_stage);

        // Reinstall sweeps only tracked stale backups whose verified hash still matches, leaving
        // untracked prefix-matching files and user-modified files untouched.
        let tracked_old = install.parent().unwrap().join(".anarlog.exe.old-tracked");
        std::fs::write(&tracked_old, b"old managed cli").unwrap();
        let tracked_hash = file_sha256(&tracked_old).unwrap();
        record_stale_managed_backup(&install, &tracked_old, tracked_hash);
        let modified_old = install.parent().unwrap().join(".anarlog.exe.old-modified");
        std::fs::write(&modified_old, b"user replaced contents").unwrap();
        record_stale_managed_backup(&install, &modified_old, "0".repeat(64));
        let manual_old = install.parent().unwrap().join(".anarlog.exe.old-manual");
        std::fs::write(&manual_old, b"manual user backup").unwrap();

        windows_copy_replace_keeping_backup(&bundled, &install).unwrap();
        assert!(
            !tracked_old.exists(),
            "tracked stale managed backup should be swept"
        );
        assert_eq!(
            std::fs::read(&modified_old).unwrap(),
            b"user replaced contents"
        );
        assert_eq!(std::fs::read(&manual_old).unwrap(), b"manual user backup");

        // Uninstalling one channel preserves the shared PATH entry while another channel's CLI
        // remains installed in the same bin directory.
        let staging_install = install.parent().unwrap().join("anarlog-staging.exe");
        std::fs::write(&staging_install, b"staging cli").unwrap();
        let mut path_removed = false;
        windows_uninstall_with(&install, &bundled, |_| {
            path_removed = true;
            Ok(())
        })
        .unwrap();
        assert!(!path_removed);
        std::fs::remove_file(&staging_install).unwrap();
        windows_uninstall_with(&install, &bundled, |_| {
            path_removed = true;
            Ok(())
        })
        .unwrap();
        assert!(path_removed);
    }
}
