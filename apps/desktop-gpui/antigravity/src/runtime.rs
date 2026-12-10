//! Where the agent comes from: a compatible `antigravity-acp` on `PATH`, or Google's archive
//! downloaded on request, checked against the pinned size and SHA-256 and by an ACP `initialize`.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::{Error, agent::Agent, release};

/// Agents before 1.5.1 serve their models only to Google's own editors.
const MIN_VERSION: (u64, u64, u64) = (1, 5, 1);
const AGENT_NAME: &str = "antigravity-acp";
/// Where the downloaded agent lives, and the record of what was installed there.
const AGENT_DIR: &str = "agent";
const INSTALLED: &str = "installed.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Installed {
    version: String,
    executable: String,
    harness: String,
    args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The user's own `antigravity-acp` on `PATH`.
    Path,
    /// Google's archive that Anarlog downloaded.
    Managed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runtime {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub harness: Option<PathBuf>,
    pub source: Source,
    pub version: String,
}

/// A file's path, size and modification time.
type Key = (PathBuf, u64, Option<SystemTime>);

/// What starting a `PATH` candidate found.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Checked {
    /// A supported `antigravity-acp`, at this version.
    Compatible(String),
    /// It answered, but isn't a supported `antigravity-acp`.
    Incompatible,
    /// It couldn't be asked, say for want of a temporary directory. It's asked again when used,
    /// but Settings offers the download meanwhile.
    Unanswered,
}

/// The last `PATH` candidate checked, so a compatible agent isn't started on every request.
static CHECKED: Mutex<Option<(Key, Checked)>> = Mutex::new(None);

fn executable_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

/// `antigravity-acp` in an absolute `PATH` directory, resolved through links.
pub fn on_path() -> Option<PathBuf> {
    let name = executable_name(AGENT_NAME);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|path| is_executable(path))
        .and_then(|path| std::fs::canonicalize(path).ok())
}

/// The registry's launch arguments for this platform, which a `PATH` install shares.
fn platform_args() -> Vec<String> {
    release::current()
        .map(|asset| asset.args.iter().map(|arg| (*arg).to_owned()).collect())
        .unwrap_or_default()
}

fn harness_beside(program: &Path) -> Option<PathBuf> {
    let name = executable_name("localharness_external");
    let harness = program.parent()?.join(name);
    harness.is_file().then_some(harness)
}

pub(crate) fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Starts `runtime` and returns the name and version it answers `initialize` with.
async fn identify(
    runtime: &Runtime,
    profile: &Path,
    client_version: &str,
) -> Result<(String, String), Error> {
    let cwd = tempfile::tempdir()
        .map_err(|error| Error::Failed(format!("Couldn't prepare Google Antigravity: {error}")))?;
    let agent = Agent::spawn(runtime, profile, cwd.path(), None)?;
    let reply = tokio::time::timeout(
        Duration::from_secs(60),
        crate::initialize(&agent, client_version),
    )
    .await;
    agent.close().await;
    let info =
        reply.map_err(|_| Error::Failed("Google Antigravity didn't start in time.".into()))??;
    let field = |key: &str| {
        info["agentInfo"][key]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    Ok((field("name"), field("version")))
}

/// The version of an agent that answered as `name`, if it's a supported `antigravity-acp`.
fn supported(name: &str, version: &str) -> Result<String, Error> {
    if name != AGENT_NAME {
        return Err(Error::Failed(
            "This program isn't Google's antigravity-acp agent.".into(),
        ));
    }
    match parse_version(version) {
        Some(found) if found >= MIN_VERSION => Ok(version.to_owned()),
        Some(_) => Err(Error::Failed(format!(
            "Google Antigravity {version} is too old. Version 1.5.1 or later is needed."
        ))),
        None => Err(Error::Failed(format!(
            "Google Antigravity reported a version Anarlog doesn't recognize: \"{version}\". Version 1.5.1 or later is needed."
        ))),
    }
}

/// The file's identity for the `PATH` check, and what the last check of it found, if any.
fn checked(program: &Path) -> Option<(Key, Option<Checked>)> {
    let metadata = std::fs::metadata(program).ok()?;
    let key = (program.to_owned(), metadata.len(), metadata.modified().ok());
    let cached = CHECKED
        .lock()
        .expect("path probe")
        .as_ref()
        .filter(|(checked, _)| checked == &key)
        .map(|(_, found)| found.clone());
    Some((key, cached))
}

/// The `antigravity-acp` on `PATH`, found without starting it, unless its last check failed.
pub(crate) fn path_candidate() -> Option<PathBuf> {
    let program = on_path()?;
    let (_, cached) = checked(&program)?;
    matches!(cached, None | Some(Checked::Compatible(_))).then_some(program)
}

/// Starts `runtime` and checks that it answers `initialize` as a supported `antigravity-acp`.
/// Returns its version.
async fn validate(
    runtime: &Runtime,
    profile: &Path,
    client_version: &str,
) -> Result<String, Error> {
    let (name, version) = identify(runtime, profile, client_version).await?;
    supported(&name, &version)
}

/// A compatible `antigravity-acp` on `PATH`, checked once per file version. An agent that
/// couldn't be asked is asked again next time.
pub(crate) async fn from_path(profile: &Path, client_version: &str) -> Option<Runtime> {
    let program = on_path()?;
    let (key, cached) = checked(&program)?;
    let mut runtime = Runtime {
        harness: harness_beside(&program),
        program,
        args: platform_args(),
        source: Source::Path,
        version: String::new(),
    };
    let found = match cached {
        Some(Checked::Compatible(version)) => Checked::Compatible(version),
        Some(Checked::Incompatible) => return None,
        None | Some(Checked::Unanswered) => {
            let found = match identify(&runtime, profile, client_version).await {
                Ok((name, version)) => {
                    supported(&name, &version).map_or(Checked::Incompatible, Checked::Compatible)
                }
                Err(_) => Checked::Unanswered,
            };
            *CHECKED.lock().expect("path probe") = Some((key, found.clone()));
            found
        }
    };
    let Checked::Compatible(version) = found else {
        return None;
    };
    runtime.version = version;
    Some(runtime)
}

pub(crate) fn managed(dir: &Path) -> Option<Runtime> {
    let home = dir.join(AGENT_DIR);
    let installed: Installed =
        serde_json::from_slice(&std::fs::read(home.join(INSTALLED)).ok()?).ok()?;
    let plain = |name: &str| !name.is_empty() && !name.contains(['/', '\\']) && name != "..";
    if !plain(&installed.executable) || !plain(&installed.harness) {
        return None;
    }
    let program = home.join(&installed.executable);
    let harness = home.join(&installed.harness);
    (program.is_file() && harness.is_file()).then_some(Runtime {
        program,
        args: installed.args,
        harness: Some(harness),
        source: Source::Managed,
        version: installed.version,
    })
}

pub(crate) async fn install(
    dir: &Path,
    profile: &Path,
    asset: &release::Asset,
    client: &reqwest::Client,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
    cancel: &CancellationToken,
    client_version: &str,
) -> Result<Runtime, Error> {
    let failed = |error: &dyn std::fmt::Display| {
        Error::Failed(format!("Couldn't download Google Antigravity: {error}"))
    };
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| failed(&e))?;
    let staging = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(dir)
        .map_err(|e| failed(&e))?;
    let archive = staging.path().join("archive.zip");
    download(&archive, asset, client, progress, cancel).await?;

    // A Cancel from here on drops `staging`, so nothing unpacked is installed.
    let unpacked = staging.path().join("runtime");
    let (from, to) = (archive.clone(), unpacked.clone());
    tokio::task::spawn_blocking(move || anlg_model_downloader::extract_zip(from, to))
        .await
        .map_err(|e| failed(&e))?
        .map_err(|e| failed(&e))?;
    let _ = tokio::fs::remove_file(&archive).await;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    for name in [asset.executable, asset.harness] {
        let path = unpacked.join(name);
        if !path.is_file() {
            return Err(Error::Failed(format!(
                "Google's archive is missing {name}. Try again later."
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .await
                .map_err(|e| failed(&e))?;
        }
    }
    let candidate = Runtime {
        program: unpacked.join(asset.executable),
        args: asset.args.iter().map(|arg| (*arg).to_owned()).collect(),
        harness: Some(unpacked.join(asset.harness)),
        source: Source::Managed,
        version: asset.version.into(),
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        checked = validate(&candidate, profile, client_version) => checked?,
    };
    let installed = Installed {
        version: asset.version.into(),
        executable: asset.executable.into(),
        harness: asset.harness.into(),
        args: candidate.args,
    };
    let record = serde_json::to_vec(&installed).map_err(|e| failed(&e))?;
    tokio::fs::write(unpacked.join(INSTALLED), record)
        .await
        .map_err(|e| failed(&e))?;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }

    // The installed agent moves aside, not away, until the new one is in place; `staging`
    // deletes it afterwards.
    let home = dir.join(AGENT_DIR);
    let previous = staging.path().join("previous");
    if home.exists() {
        tokio::fs::rename(&home, &previous)
            .await
            .map_err(|e| failed(&e))?;
    }
    if let Err(error) = tokio::fs::rename(&unpacked, &home).await {
        if previous.exists() {
            let _ = tokio::fs::rename(&previous, &home).await;
        }
        return Err(failed(&error));
    }
    managed(dir).ok_or_else(|| Error::Failed("Google Antigravity wasn't installed.".into()))
}

async fn download(
    path: &Path,
    asset: &release::Asset,
    client: &reqwest::Client,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let failed = |error: &dyn std::fmt::Display| {
        Error::Failed(format!("Couldn't download Google Antigravity: {error}"))
    };
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        response = client.get(asset.url).send() => response,
    }
    .and_then(reqwest::Response::error_for_status)
    .map_err(|e| failed(&e))?;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| failed(&e))?;
    let mut hash = Sha256::new();
    let mut received = 0u64;
    let mut body = response.bytes_stream();
    progress(0, asset.bytes);
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            chunk = body.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|e| failed(&e))?;
        received += chunk.len() as u64;
        if received > asset.bytes {
            return Err(mismatch());
        }
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| failed(&e))?;
        progress(received, asset.bytes);
    }
    file.flush().await.map_err(|e| failed(&e))?;
    if received != asset.bytes || hex(&hash.finalize()) != asset.sha256 {
        return Err(mismatch());
    }
    Ok(())
}

fn mismatch() -> Error {
    Error::Failed(
        "The download doesn't match the size and checksum Google published, so it wasn't used."
            .into(),
    )
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_their_numbers() {
        assert_eq!(parse_version("1.5.2"), Some((1, 5, 2)));
        assert_eq!(parse_version("agy_acp_server_1.10.0-rc1"), Some((1, 10, 0)));
        assert!(parse_version("1.5.10").unwrap() >= MIN_VERSION);
        assert!(parse_version("1.4.99").unwrap() < MIN_VERSION);
        assert_eq!(parse_version("dev"), None);
    }
}
