use std::fs;
use std::fs::File;
use std::io;
use std::path::{Component, Path};

use crate::Error;

fn has_disallowed_path_prefix(raw_name: &str) -> bool {
    let bytes = raw_name.as_bytes();
    let has_windows_drive_prefix =
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';

    raw_name.starts_with('/')
        || raw_name.starts_with('\\')
        || has_windows_drive_prefix
        || Path::new(raw_name)
            .components()
            .any(|component| matches!(component, Component::RootDir | Component::Prefix(_)))
}

pub fn extract_zip(zip_path: impl AsRef<Path>, output_dir: impl AsRef<Path>) -> Result<(), Error> {
    let file = File::open(zip_path.as_ref())?;
    let mut archive = zip::ZipArchive::new(file)?;
    let output_dir = output_dir.as_ref();

    fs::create_dir_all(output_dir)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let entry_name = entry.name()?.into_owned();
        // `zip` 9's `enclosed_name()` strips leading root/prefix components instead of
        // rejecting absolute paths, so reject them explicitly before extraction.
        if has_disallowed_path_prefix(&entry_name) {
            return Err(Error::OperationFailed(format!(
                "zip entry has invalid path: {entry_name}"
            )));
        }
        let Some(enclosed_path) = entry.enclosed_name() else {
            return Err(Error::OperationFailed(format!(
                "zip entry has invalid path: {entry_name}"
            )));
        };
        let destination = output_dir.join(enclosed_path);

        if entry.is_dir() {
            fs::create_dir_all(&destination)?;
            continue;
        }

        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut out_file = File::create(&destination)?;
        io::copy(&mut entry, &mut out_file)?;
    }

    Ok(())
}
