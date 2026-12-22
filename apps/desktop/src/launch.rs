use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

use anlg_desktop_identity::{
    Channel, Locations,
    paths::STORE_FILENAME,
    store_json::StoreJson,
    webview_storage::{self, WebviewStorage},
};

use crate::platform::deeplinks::SCHEMES;

pub const COMPILED_CHANNEL: Option<&str> = option_env!("ANARLOG_CHANNEL");

const SANDBOX_DIRECTORY: &str = ".anarlog-gpui-sandbox";
const CRASH_REPORTER_SERVER_ARG: &str = "--crash-reporter-server";
const PRINT_PACKAGE_ARG: &str = "--print-package";
#[used]
static PRINT_PACKAGE_ARG_BYTES: &str = PRINT_PACKAGE_ARG;

pub const HELP: &str = "Anarlog native preview\nUsage: desktop-gpui [--profile DIRECTORY]\nDefault: $HOME/.anarlog-gpui-sandbox/library.sqlite\nUse only an isolated profile or a backup copy, never the shipping app's live profile.";

#[derive(Debug, PartialEq)]
pub enum Launch {
    Help,
    CrashReporter,
    Package,
    Run { mode: Mode, urls: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Sandbox(PathBuf),
    Channel(Channel),
}

#[derive(Clone, Debug)]
pub struct Storage {
    pub channel: Option<Channel>,
    pub root: PathBuf,
    pub database_dir: PathBuf,
    pub pointer: Option<PathBuf>,
}

impl Storage {
    pub fn sandbox(profile: &Path, permits: impl Fn(&Path) -> bool) -> anyhow::Result<Self> {
        let check = |folder: &Path| {
            anyhow::ensure!(
                permits(folder),
                "Your organization keeps Anarlog on this computer. Choose a profile on one of this computer's own drives instead of {}.",
                folder.display()
            );
            Ok(())
        };
        check(profile)?;
        let pointer = profile.with_extension("storage.json");
        let root = if pointer.exists() {
            let path: PathBuf = serde_json::from_slice(&std::fs::read(&pointer)?)?;
            check(&path)?;
            anyhow::ensure!(
                path.is_absolute() && path.is_dir(),
                "Stored native profile location is not available"
            );
            path
        } else {
            profile.to_owned()
        };
        Ok(Self {
            channel: None,
            root: root.clone(),
            database_dir: root,
            pointer: Some(pointer),
        })
    }

    pub fn channel(channel: Channel, locations: &Locations) -> Self {
        Self {
            channel: Some(channel),
            root: locations.base.clone(),
            database_dir: locations.database_dir.clone(),
            pointer: None,
        }
    }

    pub fn vault(&self) -> PathBuf {
        match self.channel {
            Some(_) => self.root.clone(),
            None => self.root.join("vault"),
        }
    }

    pub fn pending_update(&self) -> PathBuf {
        self.channel
            .and_then(|channel| anlg_desktop_identity::app_cache_dir(channel.identifier()))
            .unwrap_or_else(|| self.root.clone())
            .join("pending-update")
    }

    pub fn shipping_store(&self) -> Option<Arc<StoreJson>> {
        self.channel
            .map(|_| Arc::new(StoreJson::at(self.root.join(STORE_FILENAME))))
    }

    pub fn shipping_webview(&self) -> Option<WebviewStorage> {
        self.channel
            .map(|_| WebviewStorage::at(self.root.join(webview_storage::FILENAME)))
    }
}

pub fn parse(
    args: impl IntoIterator<Item = OsString>,
    compiled_channel: Option<&str>,
    is_debug: bool,
    home: Option<PathBuf>,
) -> anyhow::Result<Launch> {
    let args: Vec<OsString> = args.into_iter().collect();
    if args.iter().any(|arg| {
        arg.to_str()
            .is_some_and(|arg| arg.starts_with(CRASH_REPORTER_SERVER_ARG))
    }) {
        return Ok(Launch::CrashReporter);
    }

    let mut profile = None;
    let mut urls = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            tracing::warn!(argument = ?arg, "ignoring a launch argument that is not UTF-8");
            continue;
        };
        match text {
            "--help" => return Ok(Launch::Help),
            text if text == std::hint::black_box(PRINT_PACKAGE_ARG_BYTES) => {
                return Ok(Launch::Package);
            }
            "--profile" => {
                let directory = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--profile requires a directory"))?;
                profile = Some(PathBuf::from(directory));
            }
            "--background" => {}
            "--onboarding" => {
                args.next();
            }
            text if text.starts_with("--onboarding=") || text.starts_with("--updater2-") => {}
            text if is_deep_link(text) => urls.push(text.to_owned()),
            text => tracing::warn!(argument = text, "ignoring an unknown launch argument"),
        }
    }

    let mode = match (profile, compiled_channel) {
        (Some(profile), _) => Mode::Sandbox(profile),
        (None, Some(name)) => {
            let channel = Channel::from_name(name)
                .ok_or_else(|| anyhow::anyhow!("This build names an unknown channel: {name}"))?;
            anyhow::ensure!(
                channel.matches_build(is_debug),
                "A {} build can't open the {name} channel's data. Pass --profile DIRECTORY.",
                if is_debug { "debug" } else { "release" },
            );
            Mode::Channel(channel)
        }
        (None, None) => Mode::Sandbox(
            home.ok_or_else(|| anyhow::anyhow!("No home directory; pass --profile DIRECTORY"))?
                .join(SANDBOX_DIRECTORY),
        ),
    };
    Ok(Launch::Run { mode, urls })
}

pub fn relaunch_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    args.into_iter()
        .filter(|arg| !arg.to_str().is_some_and(is_deep_link))
        .collect()
}

fn is_deep_link(argument: &str) -> bool {
    argument
        .split_once(':')
        .is_some_and(|(scheme, _)| SCHEMES.contains(&scheme))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn run(values: &[&str], channel: Option<&str>, is_debug: bool) -> anyhow::Result<Launch> {
        parse(
            args(values),
            channel,
            is_debug,
            Some(PathBuf::from("/home/user")),
        )
    }

    fn sandbox(path: &str) -> Launch {
        Launch::Run {
            mode: Mode::Sandbox(PathBuf::from(path)),
            urls: vec![],
        }
    }

    #[test]
    fn unconfigured_builds_run_in_the_sandbox() {
        assert_eq!(
            run(&[], None, false).unwrap(),
            sandbox("/home/user/.anarlog-gpui-sandbox")
        );
        assert!(parse(args(&[]), None, true, None).is_err());
    }

    #[test]
    fn a_profile_always_runs_in_the_sandbox() {
        assert_eq!(
            run(&["--profile", "/tmp/p"], Some("stable"), false).unwrap(),
            sandbox("/tmp/p")
        );
        assert!(run(&["--profile"], None, true).is_err());
    }

    #[test]
    fn a_profile_off_this_computer_is_refused_before_it_is_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("p");
        let pointer = dir.path().join("p.storage.json");
        let open = |permits: &dyn Fn(&Path) -> bool| {
            Storage::sandbox(&profile, permits).map_err(|error| error.to_string())
        };

        std::fs::write(&pointer, "unreadable").unwrap();
        assert!(open(&|_| false).unwrap_err().contains("own drives"));

        std::fs::write(&pointer, r#""//server.invalid/share/library""#).unwrap();
        let is_local = |path: &Path| path.starts_with(dir.path());
        assert!(open(&is_local).unwrap_err().contains("own drives"));
        assert!(open(&|_| true).unwrap_err().contains("not available"));

        let moved = dir.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        std::fs::write(&pointer, serde_json::to_vec(&moved).unwrap()).unwrap();
        assert_eq!(open(&is_local).unwrap().root, moved);
    }

    #[test]
    fn channel_builds_use_their_channel_only_on_the_matching_build_kind() {
        let channel = |channel| Launch::Run {
            mode: Mode::Channel(channel),
            urls: vec![],
        };
        assert_eq!(
            run(&[], Some("stable"), false).unwrap(),
            channel(Channel::Stable)
        );
        assert_eq!(
            run(&[], Some("nightly"), false).unwrap(),
            channel(Channel::Nightly)
        );
        assert_eq!(
            run(&[], Some("staging"), true).unwrap(),
            channel(Channel::Staging)
        );
        assert_eq!(run(&[], Some("dev"), true).unwrap(), channel(Channel::Dev));

        for (name, is_debug) in [("stable", true), ("nightly", true), ("dev", false)] {
            assert!(run(&[], Some(name), is_debug).is_err(), "{name} {is_debug}");
        }
        assert!(run(&[], Some("beta"), false).is_err());
    }

    #[test]
    fn accepts_the_arguments_shipping_is_launched_with() {
        assert_eq!(
            run(
                &[
                    "--background",
                    "--onboarding",
                    "0",
                    "--onboarding=123",
                    "--updater2-skip-startup-migration=1",
                    "-psn_0_12345",
                    "--unknown",
                    "anarlog://auth/callback?code=1",
                    "C:\\Users\\me",
                    "mailto:me@example.com",
                ],
                Some("stable"),
                false,
            )
            .unwrap(),
            Launch::Run {
                mode: Mode::Channel(Channel::Stable),
                urls: vec!["anarlog://auth/callback?code=1".into()],
            }
        );
        assert_eq!(
            run(&["--background", "--help"], None, true).unwrap(),
            Launch::Help
        );
    }

    #[test]
    fn a_restart_does_not_open_the_launch_link_again() {
        assert_eq!(
            relaunch_args(args(&[
                "--profile",
                "/tmp/p",
                "anarlog://auth/callback?code=1",
                "--background",
            ])),
            args(&["--profile", "/tmp/p", "--background"])
        );
    }

    #[test]
    fn a_crash_reporter_relaunch_exits() {
        for argument in [
            "--crash-reporter-server",
            "--crash-reporter-server=/tmp/socket",
        ] {
            assert_eq!(
                run(&["--help", argument], Some("stable"), true).unwrap(),
                Launch::CrashReporter
            );
        }
    }

    #[test]
    fn print_package_flag_stays_in_binary_for_bundle_verification() {
        let flag = ["--print", "package"].join("-");
        assert_eq!(
            run(&[&flag], Some("staging"), false).unwrap(),
            Launch::Package
        );
        let binary = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(
            binary
                .windows(flag.len())
                .any(|window| window == flag.as_bytes()),
            "compiled binary must retain {flag} bytes for bundle.py verify"
        );
    }

    #[test]
    fn channel_files_are_where_shipping_keeps_them() {
        let data = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        for channel in [
            Channel::Dev,
            Channel::Staging,
            Channel::Nightly,
            Channel::Stable,
        ] {
            let is_debug = channel == Channel::Dev;
            let shipping = anlg_storage::global::compute_default_base_in(
                data.path(),
                channel.identifier(),
                is_debug,
            );
            let locations =
                Locations::resolve_in(data.path(), local.path(), channel.identifier(), is_debug);
            let storage = Storage::channel(channel, &locations);
            assert_eq!(storage.root, shipping, "{channel:?}");
            assert_eq!(storage.database_dir, locations.database_dir, "{channel:?}");
            assert_eq!(storage.vault(), shipping, "{channel:?}");
            assert_eq!(storage.pointer, None);
        }
        let legacy_data = tempfile::tempdir().unwrap();
        let legacy_local = tempfile::tempdir().unwrap();
        let bundle_dir = legacy_data.path().join(Channel::Stable.identifier());
        std::fs::create_dir(&bundle_dir).unwrap();
        std::fs::write(
            bundle_dir.join(anlg_desktop_identity::paths::DB_FILENAME),
            "",
        )
        .unwrap();
        let legacy_locations = Locations::resolve_in(
            legacy_data.path(),
            legacy_local.path(),
            Channel::Stable.identifier(),
            false,
        );
        let legacy_storage = Storage::channel(Channel::Stable, &legacy_locations);
        assert_ne!(legacy_storage.root, legacy_storage.database_dir);
        assert_eq!(legacy_storage.database_dir, bundle_dir);

        let sandbox = Storage {
            channel: None,
            root: PathBuf::from("/profile"),
            database_dir: PathBuf::from("/profile"),
            pointer: None,
        };
        assert_eq!(sandbox.vault(), PathBuf::from("/profile/vault"));
    }
}
