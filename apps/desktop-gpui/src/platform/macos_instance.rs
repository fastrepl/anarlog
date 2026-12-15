use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub(super) const RESTART_PARENT_PID: &str = "ANARLOG_RESTART_PARENT_PID";

unsafe extern "C" {
    // getppid() takes no arguments and has no caller-side safety requirements.
    safe fn getppid() -> i32;
}

pub fn claim(database: &Path) -> io::Result<Option<File>> {
    let parent = getppid();
    let wait = (parent > 1
        && std::env::var(RESTART_PARENT_PID)
            .ok()
            .and_then(|value| value.parse().ok())
            == Some(parent))
    .then_some(Duration::from_secs(10));
    claim_with_wait(database, wait)
}

fn claim_with_wait(database: &Path, wait: Option<Duration>) -> io::Result<Option<File>> {
    let directory = database.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Anarlog database has no directory",
        )
    })?;
    fs::create_dir_all(directory)?;
    // Keep the inode: unlinking a locked file lets another launch lock a replacement.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".anarlog-instance.lock"))?;
    let deadline = wait.map(|duration| Instant::now() + duration);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {
                let Some(deadline) = deadline else {
                    return Ok(None);
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Anarlog did not release the library before relaunch",
                    ));
                }
                thread::sleep(remaining.min(Duration::from_millis(50)));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_launches_cannot_share_a_library_and_restarts_wait_for_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("stable/app.db");
        let separate = root.path().join("sandbox/library.sqlite");
        let first = claim_with_wait(&database, None).unwrap().unwrap();
        assert!(claim_with_wait(&database, None).unwrap().is_none());
        assert!(claim_with_wait(&separate, None).unwrap().is_some());
        assert_eq!(
            claim_with_wait(&database, Some(Duration::from_millis(10)))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut,
        );

        thread::scope(|scope| {
            let replacement =
                scope.spawn(|| claim_with_wait(&database, Some(Duration::from_secs(2))));
            assert!(claim_with_wait(&database, None).unwrap().is_none());
            drop(first);
            assert!(replacement.join().unwrap().unwrap().is_some());
        });
    }
}
