use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const PARTIAL: &str = ".partial";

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

pub fn find(dir: &Path) -> Option<(String, PathBuf)> {
    fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let version = entry.file_name().into_string().ok()?;
        (version != PARTIAL && entry.file_type().ok()?.is_file()).then(|| (version, entry.path()))
    })
}

pub fn launch_timeouts(dir: &Path, version: &str) -> u32 {
    fs::read_to_string(retry_marker(dir))
        .ok()
        .and_then(|marker| {
            let (marked, timeouts) = marker.split_once(' ')?;
            (marked == version).then(|| timeouts.trim().parse().ok())?
        })
        .unwrap_or(0)
}

pub fn record_launch_timeout(dir: &Path, version: &str, timeouts: u32) {
    if let Err(error) = fs::write(retry_marker(dir), format!("{version} {timeouts}")) {
        tracing::warn!(%error, "the pending update's launch timeout was not recorded");
    }
}

fn retry_marker(dir: &Path) -> PathBuf {
    dir.with_extension("retry")
}

pub fn clear(dir: &Path) {
    if let Err(error) = fs::remove_dir_all(dir)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "the pending update was not removed");
    }
    if let Err(error) = fs::remove_file(retry_marker(dir))
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "the pending update's launch timeout was not removed");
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

    #[test]
    fn a_launch_timeout_is_kept_across_restaging_the_same_version_and_cleared_with_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pending-update");
        save(&dir, "2.0.14", b"two").unwrap();
        assert_eq!(launch_timeouts(&dir, "2.0.14"), 0);

        record_launch_timeout(&dir, "2.0.14", 1);
        save(&dir, "2.0.14", b"two").unwrap();
        assert_eq!(launch_timeouts(&dir, "2.0.14"), 1);
        assert_eq!(
            find(&dir).unwrap().0,
            "2.0.14",
            "the record isn't an update"
        );

        save(&dir, "2.0.15", b"three").unwrap();
        assert_eq!(
            launch_timeouts(&dir, "2.0.15"),
            0,
            "a newer update starts over"
        );

        record_launch_timeout(&dir, "2.0.15", 2);
        clear(&dir);
        assert_eq!(launch_timeouts(&dir, "2.0.15"), 0);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
