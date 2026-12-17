use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io, thread,
    time::{Duration, Instant},
};

use anlg_desktop_identity::Channel;

use crate::launch::Storage;

pub(super) const RESTART_PARENT_PID: &str = "ANARLOG_RESTART_PARENT_PID";

unsafe extern "C" {
    safe fn getppid() -> i32;
}

pub fn claim(storage: &Storage) -> io::Result<Option<File>> {
    let parent = getppid();
    let wait = (parent > 1
        && std::env::var(RESTART_PARENT_PID)
            .ok()
            .and_then(|value| value.parse().ok())
            == Some(parent))
    .then_some(Duration::from_secs(10));
    claim_with_wait(storage, wait)
}

fn claim_with_wait(storage: &Storage, wait: Option<Duration>) -> io::Result<Option<File>> {
    let directory = &storage.database_dir;
    let channel = storage.channel.map_or("sandbox", Channel::name);
    fs::create_dir_all(directory)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!(".anarlog-{channel}-instance.lock")))?;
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
        let profile = |name| Storage {
            channel: None,
            root: root.path().join(name),
            database_dir: root.path().join(name),
            pointer: None,
        };
        let storage = profile("first");
        let first = claim(&storage).unwrap().unwrap();
        assert!(claim(&storage).unwrap().is_none());
        assert!(claim(&profile("separate")).unwrap().is_some());
        assert_eq!(
            claim_with_wait(&storage, Some(Duration::from_millis(10)))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut,
        );

        thread::scope(|scope| {
            let replacement =
                scope.spawn(|| claim_with_wait(&storage, Some(Duration::from_secs(2))));
            assert!(claim(&storage).unwrap().is_none());
            drop(first);
            assert!(replacement.join().unwrap().unwrap().is_some());
        });
    }

    #[test]
    fn shared_library_allows_both_url_handlers_but_only_once_each() {
        let root = tempfile::tempdir().unwrap();
        let storage = |channel: Channel| {
            let locations = anlg_desktop_identity::Locations::resolve_in(
                root.path(),
                root.path(),
                channel.identifier(),
                false,
            );
            Storage::channel(channel, &locations)
        };
        let stable = storage(Channel::Stable);
        let nightly = storage(Channel::Nightly);
        assert_eq!(stable.database_dir, nightly.database_dir);
        let _stable = claim(&stable).unwrap().unwrap();
        let _nightly = claim(&nightly).unwrap().unwrap();
        assert!(claim(&stable).unwrap().is_none());
        assert!(claim(&nightly).unwrap().is_none());
    }
}
