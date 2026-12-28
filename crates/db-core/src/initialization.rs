use std::ffi::CStr;
use std::sync::{Mutex, PoisonError};

use libsqlite3_sys::{SQLITE_OK, sqlite3_errstr, sqlite3_initialize};

pub(crate) fn initialize_sqlite() -> Result<(), sqlx::Error> {
    static INITIALIZATION: Mutex<()> = Mutex::new(());

    let _guard = INITIALIZATION
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let code = unsafe { sqlite3_initialize() };
    if code == SQLITE_OK {
        return Ok(());
    }

    let message = unsafe { CStr::from_ptr(sqlite3_errstr(code)) }
        .to_string_lossy()
        .into_owned();
    Err(sqlx::Error::Configuration(Box::new(
        anlg_cloudsync::Error::Sqlite { code, message },
    )))
}

#[cfg(test)]
mod tests {
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, OnceLock};

    use libsqlite3_sys::{
        SQLITE_CONFIG_GETPCACHE2, SQLITE_CONFIG_PCACHE2, SQLITE_NOMEM, sqlite3_config,
        sqlite3_pcache_methods2,
    };

    use super::*;
    use crate::{Db, DbStorage, open_app_db};

    type Initialize = unsafe extern "C" fn(*mut c_void) -> c_int;

    static DEFAULT_INITIALIZE: OnceLock<Initialize> = OnceLock::new();
    static REMAINING_FAILURES: AtomicUsize = AtomicUsize::new(2);

    unsafe extern "C" fn initialize_after_failures(argument: *mut c_void) -> c_int {
        let failed = REMAINING_FAILURES
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok();
        if failed {
            SQLITE_NOMEM
        } else {
            unsafe { DEFAULT_INITIALIZE.get().unwrap()(argument) }
        }
    }

    fn fail_first_initializations() {
        let mut methods = std::mem::MaybeUninit::<sqlite3_pcache_methods2>::uninit();
        unsafe {
            assert_eq!(
                sqlite3_config(SQLITE_CONFIG_GETPCACHE2, methods.as_mut_ptr()),
                SQLITE_OK
            );
            let mut methods = methods.assume_init();
            DEFAULT_INITIALIZE.set(methods.xInit.unwrap()).unwrap();
            methods.xInit = Some(initialize_after_failures);
            assert_eq!(
                sqlite3_config(SQLITE_CONFIG_PCACHE2, &raw mut methods),
                SQLITE_OK
            );
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn failed_sqlite_initialization_is_returned_and_concurrent_opens_recover() {
        const CHILD: &str = "ANLG_TEST_SQLITE_INITIALIZATION";
        const OPENERS: usize = 8;

        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "initialization::tests::failed_sqlite_initialization_is_returned_and_concurrent_opens_recover",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }

        fail_first_initializations();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");

        for remaining in [1, 0] {
            let error = block_on(open_app_db(DbStorage::Local(&path), 1)).unwrap_err();
            assert!(error.to_string().contains("sqlite error 7"), "{error}");
            assert_eq!(REMAINING_FAILURES.load(Ordering::SeqCst), remaining);
            assert!(!path.exists());
        }

        let barrier = Barrier::new(OPENERS);
        std::thread::scope(|scope| {
            for index in 0..OPENERS {
                let path = dir.path().join(format!("app-{index}.db"));
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    block_on(async {
                        let sync = index % 2 == 0;
                        let db = if sync {
                            open_app_db(DbStorage::Local(&path), 1).await.unwrap()
                        } else {
                            Db::connect_local_plain(&path).await.unwrap()
                        };
                        assert_eq!(db.cloudsync_enabled(), sync);
                        db.pool().close().await;
                    });
                });
            }
        });
    }
}
