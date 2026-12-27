mod common;

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{LazyLock, Mutex, Once, OnceLock, mpsc};

use common::{
    TestRuntime, TestSink, expect_empty_result, expect_result, insert_daily_note,
    subscribe_all_daily_notes,
};
use libsqlite3_sys::{
    SQLITE_IOERR_FSYNC, SQLITE_OK, SQLITE_OPEN_WAL, sqlite3_file, sqlite3_io_methods, sqlite3_vfs,
    sqlite3_vfs_find, sqlite3_vfs_register,
};
use serde_json::json;
use tokio::sync::{broadcast::error::TryRecvError, oneshot};

enum Fault {
    Pause(oneshot::Sender<()>, mpsc::Receiver<()>),
    Fail,
}

type SyncFn = unsafe extern "C" fn(*mut sqlite3_file, c_int) -> c_int;

static SYSTEM_VFS: AtomicPtr<sqlite3_vfs> = AtomicPtr::new(ptr::null_mut());
static SYSTEM_SYNC: OnceLock<SyncFn> = OnceLock::new();
static WAL_METHODS: OnceLock<sqlite3_io_methods> = OnceLock::new();
static OPEN_WALS: LazyLock<Mutex<HashMap<usize, String>>> = LazyLock::new(Mutex::default);
static FAULTS: LazyLock<Mutex<HashMap<String, Fault>>> = LazyLock::new(Mutex::default);

#[allow(unsafe_code)]
fn install_faulty_vfs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| unsafe {
        let system = sqlite3_vfs_find(ptr::null());
        SYSTEM_VFS.store(system, Ordering::SeqCst);
        let vfs = Box::leak(Box::new(sqlite3_vfs {
            zName: c"faulty-wal".as_ptr(),
            pNext: ptr::null_mut(),
            xOpen: Some(open_file),
            ..*system
        }));
        assert_eq!(sqlite3_vfs_register(vfs, 1), SQLITE_OK);
    });
}

#[allow(unsafe_code)]
unsafe extern "C" fn open_file(
    _vfs: *mut sqlite3_vfs,
    name: *const c_char,
    file: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    unsafe {
        let system = SYSTEM_VFS.load(Ordering::SeqCst);
        let result = (*system).xOpen.unwrap()(system, name, file, flags, out_flags);
        if result == SQLITE_OK && flags & SQLITE_OPEN_WAL != 0 {
            let directory = Path::new(CStr::from_ptr(name).to_str().unwrap())
                .parent()
                .unwrap();
            OPEN_WALS
                .lock()
                .unwrap()
                .insert(file as usize, directory_name(directory));
            let methods = *(*file).pMethods;
            SYSTEM_SYNC.get_or_init(|| methods.xSync.unwrap());
            (*file).pMethods = WAL_METHODS.get_or_init(|| sqlite3_io_methods {
                xSync: Some(sync_wal),
                ..methods
            });
        }
        result
    }
}

#[allow(unsafe_code)]
unsafe extern "C" fn sync_wal(file: *mut sqlite3_file, flags: c_int) -> c_int {
    let directory = OPEN_WALS.lock().unwrap()[&(file as usize)].clone();
    let fault = FAULTS.lock().unwrap().remove(&directory);
    match fault {
        Some(Fault::Pause(reached, resume)) => {
            let _ = reached.send(());
            let _ = resume.recv();
        }
        Some(Fault::Fail) => return SQLITE_IOERR_FSYNC,
        None => {}
    }
    unsafe { SYSTEM_SYNC.get().unwrap()(file, flags) }
}

fn directory_name(path: &Path) -> String {
    path.file_name().unwrap().to_str().unwrap().to_string()
}

fn pause_next_commit(dir: &tempfile::TempDir) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let fault = Fault::Pause(reached_tx, resume_rx);
    FAULTS
        .lock()
        .unwrap()
        .insert(directory_name(dir.path()), fault);
    (reached_rx, resume_tx)
}

fn fail_next_commit(dir: &tempfile::TempDir) {
    FAULTS
        .lock()
        .unwrap()
        .insert(directory_name(dir.path()), Fault::Fail);
}

async fn setup_runtime() -> (tempfile::TempDir, sqlx::SqlitePool, TestRuntime) {
    install_faulty_vfs();
    common::setup_runtime().await
}

#[tokio::test]
async fn slow_commit_is_announced_only_once_its_rows_are_visible() {
    let (dir, pool, runtime) = setup_runtime().await;
    let (sink, events) = TestSink::capture();
    subscribe_all_daily_notes(&runtime, sink).await.unwrap();
    expect_empty_result(&events, 0).await;

    let notifier = runtime.db().change_notifier();
    let mut changes = notifier.subscribe();
    let seq = notifier.current_seq();
    let (reached, resume) = pause_next_commit(&dir);
    let writer = pool.clone();
    let write = tokio::spawn(async move {
        insert_daily_note(&writer, "note-slow", "2026-04-13", "user-1").await;
    });
    reached.await.unwrap();

    assert_eq!(notifier.current_seq(), seq);
    assert_eq!(changes.try_recv(), Err(TryRecvError::Empty));

    resume.send(()).unwrap();
    write.await.unwrap();
    expect_result(
        &events,
        1,
        vec![json!({ "id": "note-slow", "date": "2026-04-13" })],
    )
    .await;
}

#[tokio::test]
async fn subscribing_during_a_commit_still_delivers_its_rows() {
    let (dir, pool, runtime) = setup_runtime().await;
    let (reached, resume) = pause_next_commit(&dir);
    let writer = pool.clone();
    let write = tokio::spawn(async move {
        insert_daily_note(&writer, "note-in-flight", "2026-04-13", "user-1").await;
    });
    reached.await.unwrap();

    let (sink, events) = TestSink::capture();
    subscribe_all_daily_notes(&runtime, sink).await.unwrap();
    expect_empty_result(&events, 0).await;

    resume.send(()).unwrap();
    write.await.unwrap();
    expect_result(
        &events,
        1,
        vec![json!({ "id": "note-in-flight", "date": "2026-04-13" })],
    )
    .await;
}

#[tokio::test]
async fn failed_and_rolled_back_writes_are_never_announced() {
    let (dir, pool, runtime) = setup_runtime().await;
    let mut connection = pool.acquire().await.unwrap();
    let mut run = async |sql| sqlx::query(sql).execute(&mut *connection).await;
    let insert_note =
        "INSERT INTO daily_notes (id, date, body, user_id) VALUES ('note', '', '', '')";
    run("CREATE TABLE other_events (id TEXT)").await.unwrap();

    let notifier = runtime.db().change_notifier();
    let mut changes = notifier.subscribe();
    let seq = notifier.current_seq();

    fail_next_commit(&dir);
    run(insert_note).await.unwrap_err();

    run("BEGIN").await.unwrap();
    run(insert_note).await.unwrap();
    fail_next_commit(&dir);
    run("COMMIT").await.unwrap_err();

    run("BEGIN").await.unwrap();
    run(insert_note).await.unwrap();
    run("ROLLBACK").await.unwrap();

    assert_eq!(notifier.current_seq(), seq);

    run("INSERT INTO other_events (id) VALUES ('event')")
        .await
        .unwrap();
    let change = changes.try_recv().unwrap();
    assert_eq!(
        (change.table.as_str(), change.seq),
        ("other_events", seq + 1)
    );
    assert_eq!(changes.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(notifier.latest_table_seq("daily_notes"), None);
}
