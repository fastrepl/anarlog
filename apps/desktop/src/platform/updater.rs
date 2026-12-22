mod deb;
mod feed;
pub mod pending;

use std::{
    fs,
    io::{Cursor, Write},
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use desktop_runtime::{
    Result, ServiceError,
    updater::{NativeUpdater, UpdateConfig, VerifiedUpdate},
};
use sha2::Digest as _;

use crate::platform::{
    package::{self, BundleType, Os},
    windows::Restart,
};

pub const NSIS_UPDATE_ARGS: [&str; 4] = ["/P", "/R", "/UPDATE", "/ARGS"];
const LAUNCH_CHECK_TIMEOUT: Duration = Duration::from_millis(1500);
const LAUNCH_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const WINDOWS_INSTALLER_PREFIX: &str = "anarlog-updater-";
const STAGE_LOCK_FILE: &str = "stage.lock";
const STAGING_ROOT_LOCK_FILE: &str = "anarlog-updater-staging.lock";

static EXEC_LOCK: Mutex<Option<ExecutableLock>> = Mutex::new(None);
static STAGED_INSTALLER_LOCK: Mutex<Option<fs::File>> = Mutex::new(None);

struct ExecutableLock {
    path: PathBuf,
    file: Option<Held>,
}

enum Held {
    Shared(fs::File),
    Exclusive(fs::File),
}

fn open_lock_file(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(failure)
}

impl ExecutableLock {
    fn acquire_shared(path: PathBuf) -> Result<Self> {
        let mut lock = Self { path, file: None };
        lock.relock(Held::Shared(open_lock_file(&lock.path)?))?
            .then_some(lock)
            .ok_or_else(|| failure("Another Anarlog update is holding the executable lock"))
    }

    fn try_upgrade_exclusive(&mut self) -> Result<bool> {
        let gate = open_lock_file(&self.path.with_extension("gate"))?;
        if gate.try_lock().is_err() {
            return Ok(false);
        }
        let upgraded = self.relock(Held::Exclusive(open_lock_file(&self.path)?));
        if self.file.is_none() {
            self.downgrade_to_shared();
        }
        upgraded
    }

    fn downgrade_to_shared(&mut self) {
        self.file = None;
        let _ = open_lock_file(&self.path).map(|file| self.relock(Held::Shared(file)));
    }

    fn relock(&mut self, held: Held) -> Result<bool> {
        self.file = None;
        let locked = match &held {
            Held::Shared(file) => file.try_lock_shared(),
            Held::Exclusive(file) => file.try_lock(),
        };
        match locked.map(|()| self.file = Some(held)) {
            Err(fs::TryLockError::Error(error)) => Err(failure(error)),
            locked => Ok(locked.is_ok()),
        }
    }
}

fn executable_lock_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()
        .and_then(|path| fs::canonicalize(&path).or(Ok(path)))
        .map_err(failure)?;
    let digest = sha2::Sha256::digest(exe.as_os_str().as_encoded_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(std::env::temp_dir().join(format!("anarlog-exec-{hex}.lock")))
}

pub fn hold_executable_lock() {
    let mut guard = EXEC_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_some() {
        return;
    }
    match executable_lock_path().and_then(ExecutableLock::acquire_shared) {
        Ok(lock) => *guard = Some(lock),
        Err(error) => tracing::warn!(%error, "could not acquire executable lock"),
    }
}

pub fn release_executable_lock() {
    let mut guard = EXEC_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    guard.take();
}

fn ensure_sole_executable_instance() -> Result<()> {
    let mut guard = EXEC_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if guard.is_none() {
        let path = executable_lock_path()?;
        *guard = Some(ExecutableLock::acquire_shared(path)?);
    }
    let lock = guard
        .as_mut()
        .ok_or_else(|| failure("Missing executable lock"))?;
    if lock.try_upgrade_exclusive()? {
        Ok(())
    } else {
        Err(failure(
            "Close other Anarlog profiles before installing this update.",
        ))
    }
}

fn downgrade_executable_lock() {
    let mut guard = EXEC_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(lock) = guard.as_mut()
        && let Ok(gate) = open_lock_file(&lock.path.with_extension("gate"))
        && gate.try_lock().is_ok()
    {
        lock.downgrade_to_shared();
    }
}

pub fn cleanup_stale_installers() {
    cleanup_stale_installers_in(&std::env::temp_dir());
}

fn cleanup_stale_installers_in(root: &Path) {
    let Ok(root_lock) = open_lock_file(&root.join(STAGING_ROOT_LOCK_FILE)) else {
        return;
    };
    if root_lock.try_lock().is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(WINDOWS_INSTALLER_PREFIX) {
            continue;
        }
        let stage_lock = path.join(STAGE_LOCK_FILE);
        if stage_lock.exists() {
            let Ok(lock) = open_lock_file(&stage_lock) else {
                continue;
            };
            if lock.try_lock().is_err() {
                continue;
            }
            drop(lock);
        }
        let installer = path.join("installer.exe");
        if installer.exists() && fs::remove_file(&installer).is_err() {
            continue;
        }
        let _ = fs::remove_dir_all(&path);
    }
}

fn stage_windows_installer_in(bytes: &[u8], root: &Path) -> Result<(PathBuf, fs::File)> {
    stage_windows_installer_in_with(bytes, root, || {})
}

fn stage_windows_installer_in_with(
    bytes: &[u8],
    root: &Path,
    after_mkdir: impl FnOnce(),
) -> Result<(PathBuf, fs::File)> {
    if !bytes.starts_with(b"MZ") {
        return Err(failure("Expected a signed NSIS executable"));
    }
    let root_lock = open_lock_file(&root.join(STAGING_ROOT_LOCK_FILE))?;
    root_lock.lock().map_err(failure)?;
    let stage = tempfile::Builder::new()
        .prefix(WINDOWS_INSTALLER_PREFIX)
        .tempdir_in(root)
        .map_err(failure)?;
    after_mkdir();
    let lock = open_lock_file(&stage.path().join(STAGE_LOCK_FILE))?;
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => failure("Could not lock staged installer"),
        fs::TryLockError::Error(error) => failure(error),
    })?;
    drop(root_lock);
    let path = stage.path().join("installer.exe");
    let mut file = fs::File::create(&path).map_err(failure)?;
    file.write_all(bytes).map_err(failure)?;
    file.sync_all().map_err(failure)?;
    let _ = stage.keep();
    Ok((path, lock))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageKind {
    AppImage,
    Deb,
    MacBundle,
    WindowsNsis,
}

impl PackageKind {
    pub fn current() -> Result<Self> {
        Self::of(package::bundle_type())
    }

    fn of(bundle: Option<BundleType>) -> Result<Self> {
        match bundle {
            Some(BundleType::App) => Ok(Self::MacBundle),
            Some(BundleType::AppImage) => Ok(Self::AppImage),
            Some(BundleType::Deb) => Ok(Self::Deb),
            Some(BundleType::Nsis) => Ok(Self::WindowsNsis),
            Some(BundleType::Rpm | BundleType::Msi) | None => Err(ServiceError::Unsupported(
                "This build can't update itself. Install the new version instead.".into(),
            )),
        }
    }

    fn bundle(self) -> BundleType {
        match self {
            Self::AppImage => BundleType::AppImage,
            Self::Deb => BundleType::Deb,
            Self::MacBundle => BundleType::App,
            Self::WindowsNsis => BundleType::Nsis,
        }
    }
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "i686",
        "arm" => "armv7",
        arch => arch,
    }
}

pub fn config(channel_run: bool) -> Result<UpdateConfig> {
    let none = || ServiceError::Unsupported("This build doesn't update itself.".into());
    let channel = package::channel().ok_or_else(none)?;
    let kind = PackageKind::current()?;
    let feed = feed::feed(
        channel,
        channel_run,
        Os::CURRENT,
        arch(),
        kind.bundle(),
        std::env::var(feed::ENDPOINT_OVERRIDE).ok(),
    )
    .ok_or_else(none)?;
    let endpoints = feed
        .endpoints
        .iter()
        .map(|endpoint| url::Url::parse(endpoint))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| failure("Invalid update feed URL"))?;
    let version = package::VERSION
        .parse()
        .map_err(|_| failure("Invalid app version"))?;
    Ok(UpdateConfig::new(
        endpoints,
        version,
        feed.target,
        feed.pubkey,
    ))
}

pub fn installs_automatically() -> bool {
    matches!(
        PackageKind::current(),
        Ok(PackageKind::MacBundle | PackageKind::AppImage | PackageKind::WindowsNsis)
    )
}

pub fn install_pending(dir: &Path, channel_run: bool, managed_settings: &Path) -> Option<Restart> {
    let (version, path) = pending::find(dir)?;
    let installs = version != package::VERSION
        && installs_automatically()
        && managed_automatic_updates(managed_settings)?;
    let installed = if installs {
        match install_pending_file(dir, &version, &path, channel_run) {
            Ok(Some(restart)) => Some(restart),
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%error, %version, "the pending update was not installed");
                None
            }
        }
    } else {
        None
    };
    pending::clear(dir);
    installed
}

fn managed_automatic_updates(path: &Path) -> Option<bool> {
    let settings = anlg_db_app::managed_policy(path.parent()?).ok()?.settings;
    Some(settings.get("automatic_updates") != Some(&serde_json::Value::Bool(false)))
}

fn launch_check_limit(previous_timeouts: u32) -> Duration {
    if previous_timeouts == 1 {
        LAUNCH_RETRY_TIMEOUT
    } else {
        LAUNCH_CHECK_TIMEOUT
    }
}

fn install_pending_file(
    dir: &Path,
    version: &str,
    path: &Path,
    channel_run: bool,
) -> Result<Option<Restart>> {
    let updater = NativeUpdater::new(config(channel_run)?)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failure)?;
    let timeouts = pending::launch_timeouts(dir, version);
    let limit = launch_check_limit(timeouts);
    let (runtime, offered) = match block_on_within(runtime, limit, updater.check_now()) {
        Some((runtime, Ok(offered))) => (runtime, offered),
        Some((_, Err(error))) => {
            tracing::info!(%error, "the pending update waits for the feed");
            return Ok(None);
        }
        None => {
            tracing::info!(?limit, "the pending update waits for a slow feed");
            if timeouts < 2 {
                pending::record_launch_timeout(dir, version, timeouts + 1);
            }
            return Ok(None);
        }
    };
    let Some(release) = offered.filter(|release| release.version.to_string() == version) else {
        return Err(failure("The feed no longer offers this update"));
    };
    let update = updater.verify(release, fs::read(path).map_err(failure)?)?;
    runtime
        .block_on(NativeInstaller::current()?.install(update))
        .map(Some)
}

fn block_on_within<T>(
    runtime: tokio::runtime::Runtime,
    limit: Duration,
    future: impl Future<Output = T>,
) -> Option<(tokio::runtime::Runtime, T)> {
    match runtime.block_on(async { tokio::time::timeout(limit, future).await.ok() }) {
        Some(value) => Some((runtime, value)),
        None => {
            runtime.shutdown_background();
            None
        }
    }
}

#[derive(Clone, Debug)]
pub struct NativeInstaller {
    kind: PackageKind,
    installation: PathBuf,
}

impl NativeInstaller {
    pub fn current() -> Result<Self> {
        let kind = PackageKind::current()?;
        let installation = match kind {
            PackageKind::MacBundle => std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(app_bundle)
                .ok_or_else(|| failure("This app isn't running from its app bundle"))?,
            PackageKind::AppImage => std::env::var_os("APPIMAGE")
                .map(PathBuf::from)
                .ok_or_else(|| failure("This app isn't running from its AppImage"))?,
            PackageKind::Deb | PackageKind::WindowsNsis => {
                std::env::current_exe().map_err(failure)?
            }
        };
        Ok(Self { kind, installation })
    }

    pub async fn install(self, update: VerifiedUpdate) -> Result<Restart> {
        tokio::task::spawn_blocking(move || self.install_verified(update.bytes()))
            .await
            .map_err(failure)?
    }

    fn install_verified(&self, bytes: &[u8]) -> Result<Restart> {
        match self.kind {
            PackageKind::AppImage => {
                if !cfg!(target_os = "linux") {
                    return Err(failure("AppImage installation requires Linux"));
                }
                let parent = self
                    .installation
                    .parent()
                    .ok_or_else(|| failure("Missing installation parent"))?;
                let stage = tempfile::tempdir_in(parent).map_err(failure)?;
                let package = if bytes.starts_with(b"\x7fELF") {
                    let path = stage.path().join("update.AppImage");
                    fs::write(&path, bytes).map_err(failure)?;
                    path
                } else {
                    extract_single_package(bytes, stage.path(), false)?
                };
                fs::set_permissions(
                    &package,
                    fs::metadata(&self.installation)
                        .map_err(failure)?
                        .permissions(),
                )
                .map_err(failure)?;
                fs::File::open(&package)
                    .map_err(failure)?
                    .sync_all()
                    .map_err(failure)?;
                replace_with_backup(&package, &self.installation)?;
            }
            PackageKind::Deb => {
                if !cfg!(target_os = "linux") {
                    return Err(failure("Debian package installation requires Linux"));
                }
                let (_stage, package) = stage_deb_package(bytes)?;
                deb::install(&package)?;
            }
            PackageKind::MacBundle => {
                if !cfg!(target_os = "macos") {
                    return Err(failure("App bundle installation requires macOS"));
                }
                self.install_bundle(bytes)?;
            }
            PackageKind::WindowsNsis => {
                if !cfg!(target_os = "windows") {
                    return Err(failure("Windows installer requires Windows"));
                }
                ensure_sole_executable_instance()?;
                cleanup_stale_installers();
                match stage_windows_installer_in(bytes, &std::env::temp_dir()) {
                    Ok((path, lock)) => {
                        *STAGED_INSTALLER_LOCK
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = Some(lock);
                        return Ok(Restart::Installer(path));
                    }
                    Err(error) => {
                        downgrade_executable_lock();
                        return Err(error);
                    }
                }
            }
        }
        Ok(Restart::App)
    }

    fn install_bundle(&self, bytes: &[u8]) -> Result<()> {
        let requirement = designated_requirement(&self.installation)?;
        let parent = self
            .installation
            .parent()
            .ok_or_else(|| failure("Missing bundle parent"))?;
        match tempfile::tempdir_in(parent) {
            Ok(stage) => {
                let package = extract_single_package(bytes, stage.path(), true)?;
                verify_bundle(&package, &requirement)?;
                replace_with_backup(&package, &self.installation)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                let stage = tempfile::tempdir().map_err(failure)?;
                let package = extract_single_package(bytes, stage.path(), true)?;
                verify_bundle(&package, &requirement)?;
                replace_as_administrator(&package, &self.installation)?;
            }
            Err(error) => return Err(failure(error)),
        }
        let _ = super::process::command("/usr/bin/touch")
            .arg(&self.installation)
            .status();
        Ok(())
    }
}

fn app_bundle(executable: &Path) -> Option<PathBuf> {
    let macos = executable.parent()?;
    let bundle = macos.parent()?.parent()?;
    (macos.file_name()? == "MacOS"
        && macos.parent()?.file_name()? == "Contents"
        && bundle.extension()? == "app")
        .then(|| bundle.to_owned())
}

fn designated_requirement(bundle: &Path) -> Result<String> {
    let output = super::process::command("/usr/bin/codesign")
        .args(["-d", "-r-"])
        .arg(bundle)
        .output()
        .map_err(failure)?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("designated => "))
        .map(str::to_owned)
        .ok_or_else(|| failure("The running app has no code signature to match"))
}

fn verify_bundle(bundle: &Path, requirement: &str) -> Result<()> {
    let verified = super::process::command("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(format!("-R={requirement}"))
        .arg(bundle)
        .status()
        .map_err(failure)?
        .success();
    if verified {
        Ok(())
    } else {
        Err(failure(
            "The update isn't signed as this app; it was not installed",
        ))
    }
}

fn stage_deb_package(bytes: &[u8]) -> Result<(tempfile::TempDir, PathBuf)> {
    if !bytes.starts_with(b"!<arch>\ndebian-binary") {
        return Err(failure("Expected a Debian package"));
    }
    let stage = tempfile::Builder::new()
        .prefix("anarlog_deb_update")
        .tempdir()
        .map_err(failure)?;
    let package = stage.path().join("package.deb");
    fs::write(&package, bytes).map_err(failure)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&package, fs::Permissions::from_mode(0o644)).map_err(failure)?;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755)).map_err(failure)?;
    }
    Ok((stage, package))
}

const ADMIN_REPLACE_SCRIPT: &str = r#"on run argv
    set currentPath to quoted form of (item 1 of argv)
    set newPath to quoted form of (item 2 of argv)
    do shell script ("current=" & currentPath & "; new=" & newPath & "; parent=$(dirname -- \"$current\") && stage=$(mktemp -d \"$parent/.anarlog-update.XXXXXX\") || exit 1; trap 'rm -rf -- \"$stage\"' EXIT; mv -f -- \"$new\" \"$stage/incoming.app\" || exit 1; mv -f -- \"$current\" \"$stage/previous.app\" || exit 1; if mv -f -- \"$stage/incoming.app\" \"$current\"; then exit 0; fi; rm -rf -- \"$current\"; if mv -f -- \"$stage/previous.app\" \"$current\"; then exit 1; fi; trap - EXIT; exit 1") with administrator privileges
end run"#;

fn admin_replace_args(package: &Path, installation: &Path) -> Result<[String; 2]> {
    let argument = |path: &Path| {
        path.to_str()
            .filter(|text| !text.contains('\0'))
            .map(str::to_owned)
            .ok_or_else(|| failure("Unsupported installation path"))
    };
    Ok([argument(installation)?, argument(package)?])
}

fn replace_as_administrator(package: &Path, installation: &Path) -> Result<()> {
    let args = admin_replace_args(package, installation)?;
    let moved = super::process::command("/usr/bin/osascript")
        .args(["-e", ADMIN_REPLACE_SCRIPT, "--"])
        .args(&args)
        .status()
        .map_err(failure)?
        .success();
    if moved {
        Ok(())
    } else {
        Err(failure("The new app was not moved into place"))
    }
}

fn extract_single_package(bytes: &[u8], destination: &Path, bundle: bool) -> Result<PathBuf> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(bytes)));
    let mut total = 0u64;
    for (index, entry) in archive.entries().map_err(failure)?.enumerate() {
        let mut entry = entry.map_err(failure)?;
        total = total
            .checked_add(entry.size())
            .ok_or_else(|| failure("Archive too large"))?;
        if index >= 100_000 || total > 4 * 1024 * 1024 * 1024 {
            return Err(failure("Archive exceeds installation limits"));
        }
        let path = entry.path().map_err(failure)?.into_owned();
        if !relative_path(&path) {
            return Err(failure("Archive contains an unsafe path"));
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() {
            let link = entry
                .link_name()
                .map_err(failure)?
                .ok_or_else(|| failure("Missing symlink target"))?;
            if !relative_path(&path.parent().unwrap_or(Path::new("")).join(link)) {
                return Err(failure("Symlink leaves the installation"));
            }
        } else if !kind.is_file() && !kind.is_dir() {
            return Err(failure("Archive contains unsupported entry type"));
        }
        if !entry.unpack_in(destination).map_err(failure)? {
            return Err(failure("Archive entry escaped destination"));
        }
    }
    let paths = fs::read_dir(destination)
        .map_err(failure)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(failure)?;
    if paths.len() != 1 {
        return Err(failure("Expected one application package"));
    }
    let path = paths
        .into_iter()
        .next()
        .ok_or_else(|| failure("Empty package"))?;
    if bundle {
        if path.extension().is_none_or(|extension| extension != "app")
            || !path.join("Contents/Info.plist").is_file()
        {
            return Err(failure("Expected an app bundle"));
        }
    } else if !path.is_file()
        || path
            .extension()
            .is_none_or(|extension| extension != "AppImage")
    {
        return Err(failure("Expected one AppImage"));
    }
    Ok(path)
}

fn relative_path(path: &Path) -> bool {
    let mut depth = 0;
    for component in path.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    depth > 0
}

fn replace_with_backup(package: &Path, installation: &Path) -> Result<PathBuf> {
    let backup = installation.with_extension(format!("previous-{}", uuid::Uuid::new_v4()));
    fs::rename(installation, &backup).map_err(failure)?;
    if let Err(error) = fs::rename(package, installation) {
        fs::rename(&backup, installation).map_err(failure)?;
        return Err(failure(error));
    }
    for old in older_backups(installation, &backup) {
        let removed = if old.is_dir() {
            fs::remove_dir_all(&old)
        } else {
            fs::remove_file(&old)
        };
        if let Err(error) = removed {
            tracing::warn!(%error, path = %old.display(), "old update backup was not removed");
        }
    }
    Ok(backup)
}

fn older_backups(installation: &Path, keep: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(stem)) = (installation.parent(), installation.file_stem()) else {
        return Vec::new();
    };
    let prefix = format!("{}.previous-", stem.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path != keep)
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str()?.strip_prefix(&prefix))
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        })
        .collect()
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alone(test: &str) -> bool {
        const ALONE: &str = "ANLG_UPDATER_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let output = crate::platform::process::command(std::env::current_exe().unwrap())
            .args(["--exact", &format!("platform::updater::tests::{test}")])
            .env(ALONE, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    #[test]
    fn a_pending_update_of_the_running_version_is_dropped_and_managed_policy_can_refuse_one() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pending-update");
        let policy = root.path().join("managed_settings.json");
        pending::save(&dir, package::VERSION, b"installed").unwrap();
        assert_eq!(install_pending(&dir, true, &policy), None);
        assert_eq!(pending::find(&dir), None, "no feed check for this version");

        assert_eq!(managed_automatic_updates(&policy), Some(true));
        fs::write(
            &policy,
            r#"{"schema_version":1,"settings":{"automatic_updates":false}}"#,
        )
        .unwrap();
        assert_eq!(managed_automatic_updates(&policy), Some(false));
        fs::write(&policy, "{").unwrap();
        assert_eq!(managed_automatic_updates(&policy), None);
    }

    #[test]
    fn the_launch_feed_check_gives_up_after_its_time_limit_even_while_dns_is_stuck() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let silent_feed = std::future::pending::<()>();
        assert!(block_on_within(runtime(), Duration::from_millis(10), silent_feed).is_none());

        let (release, held) = std::sync::mpsc::channel::<()>();
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = finished.clone();
        let stuck_resolver = async move {
            tokio::task::spawn_blocking(move || {
                let _ = held.recv_timeout(Duration::from_secs(5));
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        };
        assert!(block_on_within(runtime(), Duration::from_millis(10), stuck_resolver).is_none());
        assert!(
            !finished.load(std::sync::atomic::Ordering::SeqCst),
            "the launch waited for the stuck lookup"
        );
        let _ = release.send(());

        assert_eq!(
            block_on_within(runtime(), LAUNCH_CHECK_TIMEOUT, async { 1 }).map(|(_, value)| value),
            Some(1)
        );
    }

    #[test]
    fn only_the_launch_after_a_timed_out_check_waits_longer_for_the_same_update() {
        let limits: Vec<_> = (0..4).map(launch_check_limit).collect();
        assert_eq!(
            limits,
            [
                LAUNCH_CHECK_TIMEOUT,
                LAUNCH_RETRY_TIMEOUT,
                LAUNCH_CHECK_TIMEOUT,
                LAUNCH_CHECK_TIMEOUT
            ]
        );
    }

    #[test]
    fn a_bundle_update_replaces_the_app_the_executable_runs_from() {
        assert_eq!(
            app_bundle(Path::new(
                "/Applications/Anarlog.app/Contents/MacOS/anarlog"
            )),
            Some(PathBuf::from("/Applications/Anarlog.app"))
        );
        for exe in [
            "/usr/local/bin/anarlog",
            "/Applications/Anarlog/Contents/MacOS/anarlog",
            "/Applications/Anarlog.app/Contents/Resources/anarlog",
        ] {
            assert_eq!(app_bundle(Path::new(exe)), None, "{exe}");
        }
    }

    #[test]
    fn replacement_retains_one_rollback_and_rejects_unsafe_archive_paths() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("Anarlog.app");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("version"), b"1").unwrap();
        let unrelated = root.path().join("Anarlog.previous-notes");
        fs::write(&unrelated, b"keep").unwrap();
        let mut backup = PathBuf::new();
        for version in [b"2", b"3"] {
            let new = root.path().join("new");
            fs::create_dir(&new).unwrap();
            fs::write(new.join("version"), version).unwrap();
            backup = replace_with_backup(&new, &old).unwrap();
        }
        assert_eq!(fs::read(old.join("version")).unwrap(), b"3");
        assert_eq!(fs::read(backup.join("version")).unwrap(), b"2");
        let mut left = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        left.sort();
        let mut expected = vec![old.clone(), backup, unrelated];
        expected.sort();
        assert_eq!(left, expected, "only the latest rollback copy remains");
        assert!(!relative_path(Path::new("../outside")));
        assert!(!relative_path(Path::new("/absolute")));
        assert!(relative_path(Path::new("App.app/Contents/Resources")));
        assert!(replace_with_backup(&root.path().join("missing"), &old).is_err());
        assert_eq!(fs::read(old.join("version")).unwrap(), b"3");
    }

    #[test]
    fn deb_staging_rejects_invalid_headers_and_sets_apt_readable_permissions() {
        assert!(stage_deb_package(b"not a deb").is_err());
        #[cfg_attr(not(unix), allow(unused_variables))]
        let (stage, package) = stage_deb_package(b"!<arch>\ndebian-binary").unwrap();
        assert_eq!(fs::read(&package).unwrap(), b"!<arch>\ndebian-binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(
                fs::metadata(stage.path()).unwrap().permissions().mode() & 0o777,
                0o755
            );
            assert_eq!(
                fs::metadata(&package).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
    }

    #[test]
    fn admin_replace_args_accept_quotes_spaces_and_backslashes_without_nul() {
        let installation = Path::new(r#"/Applications/Anarlog "Dev"\App.app"#);
        let package = Path::new(r"/tmp/stage'dir/Anarlog's Update.app");
        let args = admin_replace_args(package, installation).unwrap();
        assert_eq!(
            args,
            [
                r#"/Applications/Anarlog "Dev"\App.app"#,
                r"/tmp/stage'dir/Anarlog's Update.app",
            ]
        );
        assert!(admin_replace_args(Path::new("/tmp/bad\0.app"), installation).is_err());
    }

    #[test]
    fn executable_lock_blocks_exclusive_upgrade_while_another_profile_holds_shared() {
        if !alone("executable_lock_blocks_exclusive_upgrade_while_another_profile_holds_shared") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("exec.lock");

        let mut first = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
        let second = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
        assert!(!first.try_upgrade_exclusive().unwrap());

        let mut probe = ExecutableLock::acquire_shared(lock_path).unwrap();
        drop(second);
        assert!(!first.try_upgrade_exclusive().unwrap());
        assert!(!probe.try_upgrade_exclusive().unwrap());
        drop(probe);

        assert!(first.try_upgrade_exclusive().unwrap());
        first.downgrade_to_shared();
        drop(first);
    }

    #[test]
    fn windows_installer_staging_writes_executable_and_prunes_stale_directories() {
        if !alone("windows_installer_staging_writes_executable_and_prunes_stale_directories") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let keep_unrelated = root.path().join("unrelated-dir");
        fs::create_dir(&keep_unrelated).unwrap();
        assert!(stage_windows_installer_in(b"not-pe", root.path()).is_err());

        let mut cleaned_before_stage_lock = false;
        let (installer, stage_lock) =
            stage_windows_installer_in_with(b"MZ\x90\x00dummy", root.path(), || {
                let nascent = fs::read_dir(root.path())
                    .unwrap()
                    .flatten()
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.is_dir()
                            && path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.starts_with(WINDOWS_INSTALLER_PREFIX))
                    })
                    .expect("nascent staging directory created before stage.lock");
                assert!(!nascent.join(STAGE_LOCK_FILE).exists());
                cleanup_stale_installers_in(root.path());
                assert!(
                    nascent.exists(),
                    "staging root lock must protect nascent directory before stage.lock exists"
                );
                cleaned_before_stage_lock = true;
            })
            .unwrap();
        assert!(cleaned_before_stage_lock);
        assert!(installer.is_file());
        cleanup_stale_installers_in(root.path());
        assert!(
            installer.is_file(),
            "held stage lock must protect pending installer"
        );
        drop(stage_lock);
        cleanup_stale_installers_in(root.path());
        assert!(!installer.parent().unwrap().exists());
        assert!(keep_unrelated.exists());
    }

    #[test]
    fn two_profiles_starting_an_install_together_are_both_refused() {
        if !alone("two_profiles_starting_an_install_together_are_both_refused") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("exec.lock");
        for _ in 0..500 {
            let mut first = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
            let mut second = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
            let start = std::sync::Barrier::new(2);
            let (first_installs, second_installs) = std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    start.wait();
                    first.try_upgrade_exclusive().unwrap()
                });
                start.wait();
                let second = second.try_upgrade_exclusive().unwrap();
                (first.join().unwrap(), second)
            });
            assert!(!first_installs && !second_installs);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_upgrade_that_cannot_reopen_the_lock_file_keeps_the_shared_lock() {
        if !alone("an_upgrade_that_cannot_reopen_the_lock_file_keeps_the_shared_lock") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("exec.lock");
        let mut lock = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
        fs::remove_file(&lock_path).unwrap();
        fs::create_dir(&lock_path).unwrap();
        assert!(lock.try_upgrade_exclusive().is_err());
        assert!(lock.file.is_some());
    }

    #[test]
    fn an_upgrade_that_cannot_take_the_gate_is_refused_and_keeps_the_shared_lock() {
        if !alone("an_upgrade_that_cannot_take_the_gate_is_refused_and_keeps_the_shared_lock") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("anarlog-exec-test.lock");
        let gate_path = dir.path().join("anarlog-exec-test.gate");
        let keeps_shared = || {
            let probe = open_lock_file(&lock_path).unwrap();
            matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock))
                && probe.try_lock_shared().is_ok()
        };
        let mut lock = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();

        let other = open_lock_file(&gate_path).unwrap();
        other.try_lock().unwrap();
        assert!(!lock.try_upgrade_exclusive().unwrap());
        assert!(keeps_shared());
        drop(other);

        fs::remove_file(&gate_path).unwrap();
        fs::create_dir(&gate_path).unwrap();
        assert!(lock.try_upgrade_exclusive().is_err());
        assert!(keeps_shared());
    }

    #[test]
    fn an_abandoned_install_lets_other_profiles_share_the_executable_again() {
        if !alone("an_abandoned_install_lets_other_profiles_share_the_executable_again") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("exec.lock");
        let mut first = ExecutableLock::acquire_shared(lock_path.clone()).unwrap();
        assert!(first.try_upgrade_exclusive().unwrap());
        assert!(ExecutableLock::acquire_shared(lock_path.clone()).is_err());

        first.downgrade_to_shared();
        let mut second = ExecutableLock::acquire_shared(lock_path).unwrap();
        assert!(!second.try_upgrade_exclusive().unwrap());
    }
}
