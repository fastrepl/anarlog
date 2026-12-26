use std::path::{Path, PathBuf};

pub const VAULT_CONFIG_FILENAME: &str = "global.json";
const STAGING_BUNDLE_ID: &str = "com.hyprnote.staging";
const NIGHTLY_BUNDLE_ID: &str = "com.hyprnote.nightly";
const RELEASE_APP_FOLDER: &str = "anarlog";
const LEGACY_RELEASE_APP_FOLDER: &str = "hyprnote";

pub fn compute_vault_config_path(base: &Path) -> PathBuf {
    base.join(VAULT_CONFIG_FILENAME)
}

pub fn compute_default_base(bundle_id: &str) -> Option<PathBuf> {
    let data_dir = dirs::data_dir()?;
    Some(compute_default_base_in(
        &data_dir,
        bundle_id,
        cfg!(debug_assertions),
    ))
}

pub fn compute_default_base_in(data_dir: &Path, bundle_id: &str, is_debug: bool) -> PathBuf {
    data_dir.join(resolve_app_folder(data_dir, bundle_id, is_debug))
}

#[cfg(target_os = "windows")]
pub fn machine_dir() -> std::io::Result<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };

    // SAFETY: Windows allocates the returned string, which is read before it is freed once.
    let program_files = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let path = folder.to_string();
        CoTaskMemFree(Some(folder.as_ptr().cast()));
        path.map_err(std::io::Error::other)?
    };
    Ok(PathBuf::from(program_files).join("Anarlog"))
}

fn resolve_app_folder<'a>(data_dir: &Path, bundle_id: &'a str, is_debug: bool) -> &'a str {
    if is_debug || matches!(bundle_id, STAGING_BUNDLE_ID | NIGHTLY_BUNDLE_ID) {
        bundle_id
    } else if has_app_data(&data_dir.join(LEGACY_RELEASE_APP_FOLDER))
        && !has_app_data(&data_dir.join(RELEASE_APP_FOLDER))
    {
        LEGACY_RELEASE_APP_FOLDER
    } else {
        RELEASE_APP_FOLDER
    }
}

fn has_app_data(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or_else(|_| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_app_folder_uses_anarlog_for_new_stable_installs() {
        let temp = tempdir().unwrap();

        assert_eq!(
            resolve_app_folder(temp.path(), "com.hyprnote.stable", false),
            RELEASE_APP_FOLDER
        );
    }

    #[test]
    fn resolve_app_folder_keeps_legacy_stable_folder_when_it_has_data() {
        let temp = tempdir().unwrap();
        let legacy_base = temp.path().join(LEGACY_RELEASE_APP_FOLDER);
        std::fs::create_dir_all(&legacy_base).unwrap();
        std::fs::write(legacy_base.join("store.json"), "{}").unwrap();

        assert_eq!(
            resolve_app_folder(temp.path(), "com.hyprnote.stable", false),
            LEGACY_RELEASE_APP_FOLDER
        );
    }

    #[test]
    fn resolve_app_folder_prefers_anarlog_when_new_folder_has_data() {
        let temp = tempdir().unwrap();
        let legacy_base = temp.path().join(LEGACY_RELEASE_APP_FOLDER);
        let new_base = temp.path().join(RELEASE_APP_FOLDER);
        std::fs::create_dir_all(&legacy_base).unwrap();
        std::fs::create_dir_all(&new_base).unwrap();
        std::fs::write(legacy_base.join("store.json"), "{}").unwrap();
        std::fs::write(new_base.join("app.db"), "").unwrap();

        assert_eq!(
            resolve_app_folder(temp.path(), "com.hyprnote.stable", false),
            RELEASE_APP_FOLDER
        );
    }

    #[test]
    fn resolve_app_folder_ignores_empty_legacy_stable_folder() {
        let temp = tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(LEGACY_RELEASE_APP_FOLDER)).unwrap();

        assert_eq!(
            resolve_app_folder(temp.path(), "com.hyprnote.stable", false),
            RELEASE_APP_FOLDER
        );
    }

    #[test]
    fn nightly_keeps_its_own_settings_base() {
        let temp = tempfile::tempdir().unwrap();
        for folder in [RELEASE_APP_FOLDER, LEGACY_RELEASE_APP_FOLDER] {
            std::fs::create_dir(temp.path().join(folder)).unwrap();
            std::fs::write(temp.path().join(folder).join("app.db"), "stable data").unwrap();
        }
        assert_eq!(
            resolve_app_folder(temp.path(), NIGHTLY_BUNDLE_ID, false),
            NIGHTLY_BUNDLE_ID
        );
    }

    #[test]
    fn resolve_app_folder_returns_bundle_id_in_debug_builds() {
        assert_eq!(
            resolve_app_folder(Path::new("/tmp"), "com.hyprnote.stable", true),
            "com.hyprnote.stable"
        );
    }
}
