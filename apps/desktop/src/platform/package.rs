use std::path::{Path, PathBuf};

use anlg_desktop_identity::Channel;

pub const VERSION: &str = version(option_env!("APP_VERSION"), env!("CARGO_PKG_VERSION"));

const fn version(release: Option<&'static str>, cargo: &'static str) -> &'static str {
    match release {
        Some(release) if !release.is_empty() => release,
        _ => cargo,
    }
}

pub fn channel() -> Option<Channel> {
    crate::launch::COMPILED_CHANNEL.and_then(Channel::from_name)
}

const SANDBOX_ID: &str = "com.anarlog.gpui.sandbox";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppIds {
    pub app_user_model_id: &'static str,
    pub window_class: &'static str,
    pub name: &'static str,
}

impl AppIds {
    pub fn current() -> Self {
        Self::of(channel())
    }

    pub fn of(channel: Option<Channel>) -> Self {
        match channel {
            Some(channel) => Self {
                app_user_model_id: channel.identifier(),
                window_class: channel.executable(),
                name: channel.product_name(),
            },
            None => Self {
                app_user_model_id: SANDBOX_ID,
                window_class: SANDBOX_ID,
                name: "Anarlog GPUI",
            },
        }
    }
}

pub fn window_app_id() -> Option<String> {
    Some(AppIds::current().window_class.into())
}

pub fn tray_channel(channel: Option<Channel>) -> &'static str {
    match channel {
        Some(Channel::Stable) => "stable",
        Some(Channel::Staging) => "staging",
        _ => "dev",
    }
}

pub fn report() -> serde_json::Value {
    let exe = std::env::current_exe().ok();
    let resources = exe.as_deref().and_then(Resources::installed);
    serde_json::json!({
        "channel": channel().map(Channel::name),
        "version": VERSION,
        "bundle_type": bundle_type().map(|kind| format!("{kind:?}")),
        "resources": resources.as_ref().map(|resources| &resources.dir),
        "executables": resources.as_ref().map(|resources| &resources.executables),
    })
}

#[used]
static mut BUNDLE_TYPE: &str = "__TAURI_BUNDLE_TYPE_VAR_UNK";

const BUNDLE_TYPE_PREFIX: &str = "__TAURI_BUNDLE_TYPE_VAR_";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleType {
    App,
    Deb,
    Rpm,
    AppImage,
    Nsis,
    Msi,
}

pub fn bundle_type() -> Option<BundleType> {
    let marker = unsafe { std::ptr::read_volatile(&raw const BUNDLE_TYPE) };
    bundle_type_of(marker, cfg!(target_os = "macos"))
}

fn bundle_type_of(marker: &str, macos: bool) -> Option<BundleType> {
    match marker.strip_prefix(BUNDLE_TYPE_PREFIX) {
        Some("DEB") => Some(BundleType::Deb),
        Some("RPM") => Some(BundleType::Rpm),
        Some("APP") => Some(BundleType::AppImage),
        Some("NSS") => Some(BundleType::Nsis),
        Some("MSI") => Some(BundleType::Msi),
        _ => macos.then_some(BundleType::App),
    }
}

pub fn launch_executable() -> std::io::Result<PathBuf> {
    if bundle_type() == Some(BundleType::AppImage)
        && let Some(appimage) = std::env::var_os("APPIMAGE")
    {
        return Ok(PathBuf::from(appimage));
    }
    std::env::current_exe()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Linux,
    Windows,
}

impl Os {
    pub const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else if cfg!(windows) {
        Self::Windows
    } else {
        Self::Linux
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resources {
    dir: PathBuf,
    executables: PathBuf,
    os: Os,
    sources: bool,
}

impl Resources {
    pub fn current() -> Option<Self> {
        if let Some(dir) = std::env::var_os("ANARLOG_NATIVE_RESOURCES")
            .map(PathBuf::from)
            .filter(|dir| crate::device_only::permits_launch_path(dir))
        {
            return Some(Self {
                executables: dir.clone(),
                dir,
                os: Os::CURRENT,
                sources: false,
            });
        }
        let exe = std::env::current_exe().ok()?;
        if cfg!(debug_assertions) {
            return Some(Self {
                dir: Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/resources"),
                executables: exe.parent()?.to_owned(),
                os: Os::CURRENT,
                sources: true,
            });
        }
        Self::installed(&exe)
    }

    pub fn installed(exe: &Path) -> Option<Self> {
        Self::packaged(
            Os::CURRENT,
            exe,
            channel().map(Channel::product_name),
            std::env::var_os("APPDIR").map(PathBuf::from),
        )
    }

    pub fn packaged(
        os: Os,
        exe: &Path,
        product: Option<&str>,
        appdir: Option<PathBuf>,
    ) -> Option<Self> {
        let executables = exe.parent()?.to_owned();
        let dir = match os {
            Os::MacOs => executables.parent()?.join("Resources"),
            Os::Windows => executables.clone(),
            Os::Linux => match product {
                None => executables.clone(),
                Some(product) => {
                    let lib = Path::new("lib").join(product);
                    let beside = executables.parent()?.join(&lib);
                    if beside.is_dir() {
                        beside
                    } else {
                        appdir
                            .unwrap_or_else(|| PathBuf::from("/"))
                            .join("usr")
                            .join(lib)
                    }
                }
            },
        };
        Some(Self {
            dir,
            executables,
            os,
            sources: false,
        })
    }

    pub fn icon(&self, name: &str) -> PathBuf {
        if self.sources {
            self.dir.join(name).join("AppIcon.icns")
        } else {
            self.dir.join("icons").join(format!("{name}.icns"))
        }
    }

    pub fn notification_icons(&self) -> PathBuf {
        self.dir.join("notification-icons")
    }

    pub fn executable(&self, name: &str) -> PathBuf {
        self.executables.join(if self.os == Os::Windows {
            format!("{name}.exe")
        } else {
            name.to_owned()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_version_comes_from_the_build_environment() {
        assert_eq!(version(Some("1.5.0"), "0.1.0"), "1.5.0");
        assert_eq!(version(Some(""), "0.1.0"), "0.1.0");
        assert_eq!(version(None, "0.1.0"), "0.1.0");
    }

    #[test]
    fn the_bundlers_marker_is_in_the_binary_once_and_reads_as_its_package() {
        let marker = format!("{BUNDLE_TYPE_PREFIX}UNK");
        let binary = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let copies = regex::bytes::Regex::new(&regex::escape(&marker))
            .unwrap()
            .find_iter(&binary)
            .count();
        assert_eq!(copies, 1, "the bundler patches the first copy it finds");

        let patched = |kind: &str| bundle_type_of(&format!("{BUNDLE_TYPE_PREFIX}{kind}"), false);
        assert_eq!(patched("DEB"), Some(BundleType::Deb));
        assert_eq!(patched("APP"), Some(BundleType::AppImage));
        assert_eq!(patched("NSS"), Some(BundleType::Nsis));
        assert_eq!(patched("MSI"), Some(BundleType::Msi));
        assert_eq!(patched("UNK"), None);
        assert_eq!(bundle_type_of(&marker, true), Some(BundleType::App));
    }
}
