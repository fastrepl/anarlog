//! A downloaded update kept on disk until it installs, so one the app didn't install as it quit
//! (a live meeting, an exit without Quit) installs at the next launch, before the window opens.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const PARTIAL: &str = ".partial";

/// Keeps `bytes` as the pending update, named by its version, replacing any other. A save that
/// fails leaves no pending update.
pub fn save(dir: &Path, version: &str, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)? {
        fs::remove_file(entry?.path())?;
    }
    let partial = dir.join(PARTIAL);
    let saved = fs::File::create(&partial)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&partial, dir.join(version)));
    if saved.is_err() {
        let _ = fs::remove_file(&partial);
    }
    saved
}

/// The pending update's version and file; a save that didn't finish leaves none.
pub fn find(dir: &Path) -> Option<(String, PathBuf)> {
    fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let version = entry.file_name().into_string().ok()?;
        (version != PARTIAL && entry.file_type().ok()?.is_file()).then(|| (version, entry.path()))
    })
}

pub fn clear(dir: &Path) {
    if let Err(error) = fs::remove_dir_all(dir)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "the pending update was not removed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_update_survives_until_cleared_and_an_unfinished_save_leaves_none() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pending-update");
        assert_eq!(find(&dir), None);

        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(PARTIAL), b"half").unwrap();
        assert_eq!(find(&dir), None, "an interrupted save isn't an update");

        save(&dir, "2.0.13", b"one").unwrap();
        save(&dir, "2.0.14", b"two").unwrap();
        let (version, path) = find(&dir).unwrap();
        assert_eq!(version, "2.0.14");
        assert_eq!(fs::read(path).unwrap(), b"two");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        assert!(save(&dir, "missing/2.0.15", b"three").is_err());
        assert_eq!(find(&dir), None, "a failed save keeps neither update");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "nor its partial file"
        );

        save(&dir, "2.0.14", b"two").unwrap();
        clear(&dir);
        assert_eq!(find(&dir), None);
        clear(&dir);
    }
}
